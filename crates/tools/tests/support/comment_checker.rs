//! Deterministic external CLI double: strict upstream protocol and explicit IPC.
use std::collections::HashSet;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
#[cfg(windows)]
use uds_windows::UnixStream;

fn ready(socket: &str) -> UnixStream {
    let mut stream = UnixStream::connect(socket).unwrap();
    writeln!(stream, "{}", std::process::id()).unwrap();
    stream
}

fn block(stream: &mut UnixStream) {
    let mut byte = [0];
    stream.read_exact(&mut byte).unwrap();
}

fn comments(content: &str) -> HashSet<String> {
    // Only line comments are needed by these protocol tests. Extraction quality
    // belongs to the external CLI; this models its old/new normalized set rule.
    content
        .lines()
        .filter_map(|line| line.split_once("//"))
        .map(|(_, comment)| comment.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    if args == ["--js-protocol-fixture"] {
        // Exercise the host dispatcher directly. This process never runs JS.
        let read = || {
            let mut line = String::new();
            let size = std::io::stdin().read_line(&mut line).unwrap();
            (size > 0).then(|| serde_json::from_str::<serde_json::Value>(&line).unwrap())
        };
        let start = read().unwrap();
        assert_eq!(start["type"], "run");
        assert_eq!(start["code"], "return await tools.mcp__fixture__read({});");
        println!(r#"{{"type":"tool_call","id":1,"name":"mcp__fixture__read","args":{{}}}}"#);
        std::io::stdout().flush().unwrap();
        if let Some(rejected) = read() {
            assert_eq!(rejected["type"], "tool_result");
            assert_eq!(rejected["id"], 1);
            assert!(rejected["error"].is_string());
            println!(r#"{{"type":"done","value":null}}"#);
        }
        return;
    }
    // Test the reviewed operation using literal argv and an exclusively
    // created record. Never launch a shell or an installed GitHub CLI here.
    #[cfg(windows)]
    if args
        .first()
        .is_some_and(|arg| arg == "--record-merge-fixture")
    {
        assert!(args[1..].starts_with(&["pr".into(), "merge".into(), "123".into()]));
        assert!(std::env::var_os("GH_TOKEN").is_none());
        assert!(std::env::var_os("HTTPS_PROXY").is_none());
        let mut file = std::fs::File::create_new("gh.called").unwrap();
        for value in &args[1..] {
            writeln!(file, "{value}").unwrap();
        }
        println!("merge executed");
        return;
    }
    #[cfg(windows)]
    if args == ["--pinned-fixture", "two words"] {
        let allowed = ["OR_ONE", "OR_TWO"];
        let mut names = std::env::vars_os().map(|(key, _)| key).collect::<Vec<_>>();
        names.sort();
        assert!(names.iter().map(|n| n.to_str().unwrap()).eq(allowed));
        for name in allowed {
            println!("{name}={}", std::env::var(name).unwrap());
        }
        return;
    }
    #[cfg(windows)]
    if args == ["--read-fixture"] {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "x");
        return;
    }
    // Reuse this standalone test binary in the project-executable smoke
    // test, without linking another fixture into every tools test build.
    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "--portable-fixture") {
        return portable_fixture(&args[1..]);
    }
    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "--project-pipe") {
        return workspace_pipe(&args[1..]);
    }
    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "--project-fixture") {
        return workspace_fixture(&args[1..]);
    }
    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "--benchmark-fixture") {
        return benchmark_fixture(&args[1..]);
    }
    #[cfg(windows)]
    if args == ["--replay-fixture"] {
        assert_eq!(std::env::var("CARGO_NET_OFFLINE").as_deref(), Ok("true"));
        assert!(std::env::var_os("EVORCH_TEST_CHECKER").is_none());
        assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
        assert_eq!(std::fs::read_to_string("answer.txt").unwrap(), "done");
        assert!(std::fs::write("answer.txt", "changed").is_err());
        assert!(std::fs::write("new.txt", "new").is_err());
        std::io::stdout()
            .write_all(&vec![b'x'; 256 * 1024])
            .unwrap();
        std::io::stderr()
            .write_all(&vec![b'y'; 256 * 1024])
            .unwrap();
        println!("output-end");
        eprintln!("error-end");
        return;
    }
    #[cfg(windows)]
    if args == ["--hold-shell"] {
        std::thread::sleep(std::time::Duration::from_secs(90));
        panic!("the cancelled benchmark should have retired this command");
    }
    #[cfg(windows)]
    if args == ["--publish-search"] {
        std::fs::write("notes.txt", b"updated").unwrap();
        println!("published");
        return;
    }
    if args == ["--descendant"] {
        let mut stream = ready("checker.child.sock");
        block(&mut stream);
        panic!("descendant must be stopped by the supervisor");
    }
    assert_eq!(args.len(), 3);
    assert_eq!(&args[..2], ["check", "--prompt"]);
    #[cfg(windows)]
    if args[2] == "cache-warning-fixture" {
        let input: serde_json::Value = serde_json::from_reader(std::io::stdin()).unwrap();
        assert_eq!(input["tool_name"], "Write");
        let file = std::env::current_exe()
            .unwrap()
            .with_file_name("diagnostic.txt");
        std::io::stderr()
            .write_all(&std::fs::read(file).unwrap())
            .unwrap();
        std::process::exit(2);
    }
    #[cfg(windows)]
    if args[2] == "runtime-checker" {
        let input: serde_json::Value = serde_json::from_reader(std::io::stdin()).unwrap();
        assert_eq!(input["tool_name"], "Write");
        assert_eq!(input["tool_input"]["content"], "// comment\nfn main() {}");
        eprintln!("explain why, not what");
        std::process::exit(2);
    }
    #[cfg(windows)]
    if args[2].starts_with("lpac-") {
        return isolated(&args[2]);
    }
    std::fs::write("checker.args", format!("{}\n", args.join("\n"))).unwrap();
    std::fs::write(
        "checker.cwd",
        format!("{}\n", std::env::current_dir().unwrap().display()),
    )
    .unwrap();
    let mode = args[2].as_str();
    #[cfg(unix)]
    if mode == "launch-policy" {
        // Report what the supervisor let the checker inherit: whether it leads
        // its own session, and where each open descriptor points.
        let leader = rustix::process::getsid(None).ok() == Some(rustix::process::getpid());
        let mut report = format!("session-leader: {leader}\n");
        for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
            let entry = entry.unwrap();
            if let Ok(target) = std::fs::read_link(entry.path()) {
                let fd = entry.file_name();
                report.push_str(&format!("{}: {}\n", fd.display(), target.display()));
            }
        }
        std::fs::write("checker.launch", report).unwrap();
    }
    if matches!(mode, "timeout" | "unread-input" | "descendant-pipe") {
        // This fixture deliberately exits without reaping its descendant: the
        // checker supervisor must stop a pipe-holding child after leader exit.
        #[expect(
            clippy::zombie_processes,
            reason = "intentional orphan cleanup fixture"
        )]
        let _child = Command::new(std::env::current_exe().unwrap())
            .arg("--descendant")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut stream = ready("checker.ready.sock");
        block(&mut stream);
        if mode == "descendant-pipe" {
            return;
        }
        panic!("checker must be stopped by the supervisor");
    }
    if mode == "large-output" {
        // Emit more than both pipe capacities before reading a large input.
        let block = [b'x'; 8192];
        for _ in 0..128 {
            std::io::stdout().write_all(&block).unwrap();
            std::io::stderr().write_all(&block).unwrap();
        }
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let value: serde_json::Value = serde_json::from_str(&input).unwrap();
    let root = value.as_object().unwrap();
    assert_eq!(root.len(), 2);
    let tool = root["tool_name"].as_str().unwrap();
    let fields = root["tool_input"].as_object().unwrap();
    assert!(fields["file_path"].is_string());
    let pairs: Vec<(&str, &str)> = match tool {
        "Write" => {
            assert_eq!(fields.len(), 2);
            vec![("", fields["content"].as_str().unwrap())]
        }
        "Edit" => {
            assert_eq!(fields.len(), 3);
            vec![(
                fields["old_string"].as_str().unwrap(),
                fields["new_string"].as_str().unwrap(),
            )]
        }
        // Upstream v0.8.2 checks each edit's old/new pair separately.
        "MultiEdit" => {
            assert_eq!(fields.len(), 2);
            let edits = fields["edits"].as_array().unwrap();
            assert!(!edits.is_empty());
            edits
                .iter()
                .map(|edit| {
                    let edit = edit.as_object().unwrap();
                    assert_eq!(edit.len(), 2);
                    (
                        edit["old_string"].as_str().unwrap(),
                        edit["new_string"].as_str().unwrap(),
                    )
                })
                .collect()
        }
        _ => panic!("upstream tool_name is case-sensitive: {tool}"),
    };
    std::fs::write("checker.input", &input).unwrap();
    writeln!(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("checker.calls")
            .unwrap(),
        "called"
    )
    .unwrap();
    if mode == "abnormal" {
        eprintln!("unexpected failure");
        std::process::exit(1);
    }
    if mode == "large-output" {
        std::process::exit(2);
    }
    let added = pairs
        .iter()
        .any(|(old, new)| comments(new).difference(&comments(old)).next().is_some());
    let fixture_warning = pairs.iter().any(|(_, new)| new.contains("fixture-warning"));
    if mode == "warning" || (mode == "comments" && added) || fixture_warning {
        eprintln!("  explain why, not what  ");
        std::process::exit(2);
    }
    println!("ignored stdout");
}

#[cfg(windows)]
fn workspace_pipe(args: &[String]) {
    let role = args[0].as_str();
    let name = match role {
        "middle" | "fail" => "試験/second.exe",
        _ => "試験/bin/check tool.exe",
    };
    assert!(
        std::env::current_dir()
            .unwrap()
            .ends_with("workspace/source/試験")
    );
    assert!(std::env::current_exe().unwrap().ends_with(name));
    assert_eq!(std::fs::read("example.txt").unwrap(), b"original");
    assert!(std::fs::write("example.txt", b"changed").is_err());
    assert!(std::fs::File::create_new("escaped").is_err());
    assert!(std::fs::write("second.exe", b"changed").is_err());
    if role == "produce" {
        println!("first");
        return;
    }
    if role == "wait" {
        eprintln!("pipeline-ready");
    }
    let mut input = String::new();
    std::io::stdin()
        .take(4096)
        .read_to_string(&mut input)
        .unwrap();
    match role {
        "start" => {
            assert_eq!(&args[1..], ["a|b & c", "", "%PATH%"]);
            assert_eq!(input.trim_end(), "original");
            println!("first");
        }
        "middle" | "fail" => {
            assert_eq!(input.trim_end(), "first");
            if role == "fail" {
                std::process::exit(19);
            }
            println!("second");
        }
        "end" => {
            assert_eq!(input.trim_end(), "second");
            println!("project-pipeline-ok");
        }
        _ => panic!("unexpected input for {role}"),
    }
}

#[cfg(windows)]
fn workspace_fixture(args: &[String]) {
    let cwd = std::env::current_dir().unwrap();
    assert!(cwd.ends_with("workspace/試験"));
    assert!(
        std::env::current_exe()
            .unwrap()
            .ends_with("試験/bin/check tool.exe")
    );
    assert_eq!(std::fs::read("example.txt").unwrap(), b"original");
    assert!(std::fs::write("example.txt", b"changed").is_err());
    assert!(std::fs::File::create_new("escaped").is_err());
    if args == ["--read"] {
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
        println!("project-stdin={}", input.trim_end());
        return;
    }
    if args == ["--exit"] {
        std::process::exit(19);
    }
    if args.first().is_some_and(|word| word == "--literal-argv") {
        assert_eq!(
            &args[1..],
            [
                "",
                "two words",
                "文字",
                "a\"b",
                "tail\\",
                "x & echo hidden>escaped | sort",
                "%TEMP%",
                "a\nb"
            ]
        );
        println!("project-literal-ok");
        return;
    }
    assert_eq!(args, ["two words", "", "文字"]);
    println!("not-selected");
    println!("project-argv-ok");
}

// A standalone checker receives the same argv and JSON even though
// there is no writable project or socket directory in its package.
#[cfg(windows)]
fn isolated(mode: &str) {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(std::fs::read_dir(&cwd).unwrap().count(), 1);
    assert!(std::fs::File::create_new("write-test").is_err());
    if mode == "lpac-slow" {
        std::thread::sleep(std::time::Duration::from_secs(45));
        panic!("the supervisor should have reaped this checker");
    }
    // Force the host to drain output concurrently with the long write.
    std::io::stdout()
        .write_all(&vec![b'o'; 256 * 1024])
        .unwrap();
    let input: serde_json::Value = serde_json::from_reader(std::io::stdin()).unwrap();
    assert_eq!(input["tool_name"], "Write");
    let payload = &input["tool_input"];
    let content = payload["content"].as_str().unwrap();
    assert!(content.starts_with("// 確認") && content.len() > 512 * 1024);
    let path = payload["file_path"].as_str().unwrap();
    assert_eq!(
        std::fs::read(path).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    match mode {
        "lpac-pass" => {}
        "lpac-警告 \"text\"" => {
            eprintln!("確認 sk-abcdefghijklmnopqrstuvwxyz0123456789");
            std::process::exit(2);
        }
        _ => panic!("unexpected prompt"),
    }
}

#[cfg(windows)]
fn benchmark_fixture(args: &[String]) {
    use std::fs;
    let cwd = std::env::current_dir().unwrap();
    let exe = std::env::current_exe().unwrap();
    assert!(cwd.ends_with("workspace/source"));
    assert!(exe.ends_with("workspace/verifier-bin/verify.exe"));
    assert_eq!(fs::read_dir(exe.parent().unwrap()).unwrap().count(), 1);
    assert!(Command::new(exe).arg("--blocked").status().is_err());
    assert!(fs::File::create_new("new-file").is_err());
    assert!(fs::write("answer.txt", "good").is_err());
    if args == ["--wait"] {
        std::thread::sleep(std::time::Duration::from_secs(60));
        panic!("the supervisor must stop the verifier");
    }
    if args == ["--large"] {
        std::io::stdout().write_all(&vec![b'x'; 512 << 10]).unwrap();
        std::process::exit(7);
    }
    assert_eq!(args, ["two words", "", "文字"]);
    assert!(!fs::exists("target/poison").unwrap());
    assert!(!fs::exists(".benchmark-tool-output").unwrap());
    assert_eq!(fs::read(".gitignore").unwrap(), b"ignored.txt\n");
    assert!(
        fs::read_to_string("verify.sh")
            .unwrap()
            .starts_with("test ! -e")
    );
    if fs::exists("planted.dll").unwrap() {
        use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt};
        use windows_sys::Win32::{
            Storage::FileSystem::FILE_EXECUTE,
            System::LibraryLoader::{DONT_RESOLVE_DLL_REFERENCES, LoadLibraryExW},
        };
        assert!(fs::read("planted.dll").unwrap().starts_with(b"MZ"));
        assert_eq!(
            fs::File::options()
                .access_mode(FILE_EXECUTE)
                .open("planted.dll")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied,
        );
        let path: Vec<u16> = cwd
            .join("planted.dll")
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        // SAFETY: the absolute filename is terminated. Request a loader
        // mapping without running any DLL initialization or resolving imports.
        let dll = unsafe {
            LoadLibraryExW(
                path.as_ptr(),
                std::ptr::null_mut(),
                DONT_RESOLVE_DLL_REFERENCES,
            )
        };
        assert!(dll.is_null(), "a data file was loadable as executable code");
        println!("loader-denied");
    }
    if fs::read("answer.txt").unwrap() != b"good" {
        std::process::exit(7);
    }
    println!("verified");
}

#[cfg(windows)]
fn portable_fixture(args: &[String]) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_EXECUTE;
    let exe = std::env::current_exe().unwrap();
    let (slot, expected): (&str, &[u8]) = match args.first().map(String::as_str) {
        Some("text" | "pass" | "reject") => ("tool-1", b"the other selected bytes"),
        Some("accept" | "after-filter") => ("tool-2", b"only the selected bytes"),
        Some("last") => ("tool-3", b"the other selected bytes"),
        _ => ("tool", b"only the selected bytes"),
    };
    assert!(exe.ends_with(format!("workspace/{slot}/check.exe")));
    assert!(
        std::env::current_dir()
            .unwrap()
            .ends_with("workspace/source/試験")
    );
    assert_eq!(
        std::fs::read(exe.with_file_name("included.dll")).unwrap(),
        expected
    );
    assert!(std::fs::read(exe.with_file_name("tool.json")).is_err());
    assert!(std::fs::write(exe.with_file_name("extra.dll"), b"bad").is_err());
    assert_eq!(std::fs::read("included.dll").unwrap(), b"project");
    assert_eq!(std::fs::read("data.txt").unwrap(), b"original");
    assert!(std::fs::write("data.txt", b"changed").is_err());
    assert_eq!(
        std::fs::File::options()
            .access_mode(FILE_EXECUTE)
            .open("data.txt")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert!(std::fs::File::create_new("created").is_err());
    let scratch = std::path::PathBuf::from(std::env::var_os("EVORCH_SCRATCH").unwrap());
    std::fs::write(scratch.join(slot), b"scratch").unwrap();
    if args == ["text"] || args == ["after-filter"] || args == ["last"] {
        let mut text = String::new();
        std::io::stdin()
            .take(4096)
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(
            text.trim_end(),
            if args == ["last"] {
                "mixed-ok"
            } else {
                "original"
            }
        );
        println!("mixed-ok");
        return;
    }
    if args == ["start"] {
        println!("original");
        return;
    }
    // More than one pipe buffer, including invalid UTF-8 and embedded NULs.
    let bytes = || [0, 255, b'|', b'\r', b'\n'].repeat(32 * 1024);
    if args == ["emit"] || args == ["fail"] {
        std::io::stdout().write_all(&bytes()).unwrap();
        std::io::stdout().flush().unwrap();
        if args == ["fail"] {
            std::process::exit(19);
        }
        return;
    }
    if args == ["accept"] || args == ["reject"] || args == ["pass", "||", "a\"|b", ""] {
        let mut input = Vec::new();
        std::io::stdin()
            .take(256 * 1024)
            .read_to_end(&mut input)
            .unwrap();
        assert_eq!(input.len(), bytes().len());
        assert!(input == bytes());
        match args[0].as_str() {
            "reject" => std::process::exit(23),
            "accept" => println!("bytes-intact"),
            _ => std::io::stdout().write_all(&input).unwrap(),
        }
        return;
    }
    if args == ["wait"] {
        // The downstream stages are waiting for EOF. Stderr is independent.
        eprintln!("portable-ready");
        std::thread::sleep(std::time::Duration::from_secs(60));
        panic!("should have been stopped");
    }
    assert_eq!(args, ["two words", "x & echo hidden", "|", "", "文字"]);
    println!("portable-ok");
}
