use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
    time::Duration,
};

fn cli() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_evorch"));
    c.args([
        "run",
        "--project",
        ".",
        "--prompt",
        "日本語 and spaces",
        "--role",
    ])
    .env("EVORCH_MODEL", "test-local");
    c
}

fn messages(peer: &TcpStream) -> serde_json::Value {
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(peer);
    let mut size = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
            size = len.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; size];
    reader.read_exact(&mut body).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(data["model"], "test-local");
    data["messages"].clone()
}

fn request(peer: &TcpStream) -> String {
    messages(peer)[1]["content"].as_str().unwrap().to_string()
}

fn reply(mut peer: TcpStream, text: &str) {
    let body = serde_json::json!({"choices":[{"message":{"content":text}}]}).to_string();
    write!(
        peer,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
    .unwrap();
}

#[test]
fn orchestrator_waits_for_both_delegates() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let accept = || server.accept().unwrap().0;
        let a = accept();
        assert_eq!(request(&a), "日本語 and spaces");
        let b = accept();
        assert_eq!(request(&b), "日本語 and spaces");
        reply(a, "first result");
        reply(b, "second result");
        let c = accept();
        let synthesis = request(&c);
        assert!(synthesis.contains("first result") && synthesis.contains("second result"));
        reply(c, "完了");
    });
    let tmp = tempfile::tempdir().unwrap();
    let output = cli()
        .env("LOCALAPPDATA", tmp.path())
        .arg("orchestrator")
        .env("EVORCH_PORT", port.to_string())
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    peer.join().unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "完了");
}

#[test]
fn configuration_error_reaches_client() {
    let output = cli()
        .arg("worker")
        .env_remove("EVORCH_MODEL")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("EVORCH_MODEL"));
}

#[test]
fn resume_preserves_messages_and_checks_model() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("設定 folder");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let first = server.accept().unwrap().0;
        let original = messages(&first);
        reply(first, "前回");
        let second = server.accept().unwrap().0;
        let next = messages(&second);
        assert_eq!(next.as_array().unwrap().len(), 4);
        assert_eq!(&next.as_array().unwrap()[..2], original.as_array().unwrap());
        assert_eq!(next[2]["role"], "assistant");
        assert_eq!(next[2]["content"], "前回");
        reply(second, "続き");
    });
    let invoke = || {
        let mut cmd = cli();
        cmd.env("EVORCH_PORT", port.to_string())
            .args(["worker", "--user-config"])
            .arg(&config);
        cmd
    };
    let first = invoke().output().unwrap();
    assert!(first.status.success(), "{first:?}");
    let stderr = String::from_utf8(first.stderr).unwrap();
    let id = stderr.trim().strip_prefix("Thread ").unwrap();
    let wrong = invoke()
        .args(["--thread", id])
        .env("EVORCH_MODEL", "different")
        .output()
        .unwrap();
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("unknown thread"));
    let second = invoke().args(["--thread", id]).output().unwrap();
    assert!(second.status.success(), "{second:?}");
    assert_eq!(String::from_utf8(second.stdout).unwrap().trim(), "続き");
    peer.join().unwrap();
}
