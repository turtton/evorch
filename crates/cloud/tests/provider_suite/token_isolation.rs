//! The provider token reaches the fixed destination and nothing else: not the command of an
//! exec, not an agent shell, not this process's environment, and no error or log line.
//!
//! The check reads `/proc` of every process this one started while all of them are alive.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::SystemTime;

use cloud::token::key;
use cloud::{CloudError, CloudProvider, EnvState, ExecSpec, ProviderKind, UsageQuery, WsConnect};
use sandbox::{CommandSpec, DirectSandbox, Sandbox};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::create;
use crate::fly::fly_with;
use crate::support::fly_fake::scripted::rig;
use crate::support::fly_fake::{
    FakeEvent, FixtureOptions, IDENTITY, close, credentials, exit, http_answer, lock, provider,
    stream_message,
};

/// Prints its pid and its environment, says so, and waits for its input to end.
const SHELL: &str = r#"printf '%s\n' "$$"; env -0; printf '\0READY\n'; read -r _"#;
/// Given to the one process that is meant to carry the sentinel.
const PLANTED: &str = "EVORCH_PLANTED";

static CAPTURED: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        // The fake's REST server logs what it receives, token included; the product does not.
        if !record.target().starts_with("wiremock") {
            let line = format!("{} {}\n", record.target(), record.args());
            let _ = Capture.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {}
}

impl io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        CAPTURED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Captures `log` and `tracing` at TRACE for the rest of the process.
fn capture_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        log::set_logger(&Capture).expect("logger");
        log::set_max_level(log::LevelFilter::Trace);
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("trace,wiremock=off")
            .with_ansi(false)
            .with_writer(|| Capture)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("subscriber");
    });
}

fn captured() -> String {
    String::from_utf8_lossy(&CAPTURED.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
}

/// `text` as JSON `\u00XX` escapes and as hexadecimal.
fn encodings(text: &str) -> [String; 3] {
    let (mut escaped, mut hex) = (String::new(), String::new());
    for byte in text.bytes() {
        let _ = write!(escaped, "\\u{byte:04x}");
        let _ = write!(hex, "{byte:02x}");
    }
    [text.to_owned(), escaped, hex]
}

fn carries(bytes: &[u8], needle: &str) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// The parent of every process that can be seen.
fn parents() -> HashMap<u32, u32> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| {
            let pid: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // The name may hold spaces; the fields after it do not.
            let parent = stat
                .rsplit_once(')')?
                .1
                .split_ascii_whitespace()
                .nth(1)?
                .parse()
                .ok()?;
            Some((pid, parent))
        })
        .collect()
}

fn descendants(root: u32) -> HashSet<u32> {
    let parents = parents();
    let mut found = HashSet::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, _) in parents.iter().filter(|(_, of)| **of == parent) {
            if found.insert(*pid) {
                frontier.push(*pid);
            }
        }
    }
    found
}

struct Shell {
    child: Child,
    pid: u32,
    environment: Vec<u8>,
}

/// An agent shell started the way `sandbox` starts one, alive and waiting.
fn shell(sandbox: &dyn Sandbox, marker: &str) -> Shell {
    let wrapped = sandbox
        .wrap(CommandSpec {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), SHELL.to_owned(), marker.to_owned()],
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap();
    let mut command = Command::new(&wrapped.program);
    command
        .args(&wrapped.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if !wrapped.inherit_env {
        command.env_clear();
    }
    command.envs(wrapped.env.iter().map(|(name, value)| (name, value)));
    let mut child = command.spawn().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut pid = String::new();
    output.read_line(&mut pid).unwrap();
    let mut environment = Vec::new();
    while !environment.ends_with(b"\0READY\n") {
        assert_ne!(output.read_until(b'\n', &mut environment).unwrap(), 0);
    }
    Shell {
        child,
        pid: pid.trim().parse().unwrap(),
        environment,
    }
}

/// A `cat` that was given the sentinel, to show that the check finds one.
fn planted(sentinel: &str, probe: &str) -> (Child, ChildStdout) {
    let mut child = Command::new("cat")
        .env(PLANTED, sentinel)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(probe.as_bytes())
        .unwrap();
    let mut output = child.stdout.take().unwrap();
    let mut echoed = vec![0; probe.len()];
    output.read_exact(&mut echoed).unwrap();
    assert_eq!(echoed, probe.as_bytes());
    (child, output)
}

#[tokio::test]
async fn the_token_stays_between_the_core_and_the_provider() {
    capture_logs();
    for target in ["hyper", "rustls", "cloud", "fastwebsockets"] {
        log::trace!(target: target, "canary-log-{target}");
    }
    tracing::trace!("canary-tracing");

    let sentinel = format!("evorch-cloud-sentinel-{}", uuid::Uuid::new_v4());
    let fly = fly_with(FixtureOptions {
        token: sentinel.clone(),
        ..FixtureOptions::default()
    })
    .await;
    let env = create(&fly.provider, "box").await;
    let listed = fly.provider.list().await.unwrap();
    assert_eq!(listed[0].state, EnvState::Awake);
    let mut events = fly.fake.events();

    let probe = format!("probe-{}\n", uuid::Uuid::new_v4());
    let spec = ExecSpec::new(["cat"]).unwrap();
    let mut stream = fly.provider.exec(&env, &spec).await.unwrap();
    stream.stdin.write_all(probe.as_bytes()).await.unwrap();
    let mut echoed = vec![0; probe.len()];
    stream.stdout.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, probe.as_bytes());
    let cat = lock(&fly.fake.execs)
        .iter()
        .find(|record| record.argv == ["cat"])
        .and_then(|record| record.pid)
        .unwrap();

    let (mut control, _control_output) = planted(&sentinel, &probe);
    let mut shells = [
        shell(
            sandbox::composition::unsandboxed().as_ref(),
            "evorch-isolation-A",
        ),
        shell(&DirectSandbox::new_unchecked(), "evorch-isolation-B"),
    ];

    let explicit = [
        (cat, "cat"),
        (control.id(), "cat"),
        (shells[0].pid, "evorch-isolation-A"),
        (shells[1].pid, "evorch-isolation-B"),
    ];
    let mut scanned = descendants(std::process::id());
    scanned.extend(explicit.iter().map(|(pid, _)| *pid));
    let mut carriers = Vec::new();
    for pid in scanned {
        let expected = explicit.iter().find(|(known, _)| *known == pid);
        let read = |file: &str| std::fs::read(format!("/proc/{pid}/{file}"));
        let (environ, cmdline) = match (read("environ"), read("cmdline")) {
            (Ok(environ), Ok(cmdline)) => (environ, cmdline),
            (Err(error), _) | (_, Err(error)) => {
                // Only a process of no interest may have gone in the meantime.
                let gone = matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH));
                assert!(gone && expected.is_none(), "pid {pid}: {error}");
                continue;
            }
        };
        if let Some((_, identity)) = expected {
            assert!(carries(&cmdline, identity), "pid {pid} is not {identity}");
        }
        if carries(&environ, &sentinel) || carries(&cmdline, &sentinel) {
            carriers.push(pid);
        }
    }
    assert!(carriers == [control.id()], "carriers: {}", carriers.len());

    let store_key = key(ProviderKind::Fly, IDENTITY);
    let own = std::fs::read("/proc/self/environ").unwrap();
    let current: Vec<u8> = std::env::vars_os()
        .flat_map(|(name, value)| [name.into_encoded_bytes(), value.into_encoded_bytes()].concat())
        .collect();
    for seen in [
        &shells[0].environment,
        &shells[1].environment,
        &own,
        &current,
    ] {
        assert!(!carries(seen, &sentinel));
        assert!(!carries(seen, &store_key));
    }

    // Everything that was looked at was alive.
    assert!(control.try_wait().unwrap().is_none());
    for shell in &mut shells {
        assert!(shell.child.try_wait().unwrap().is_none());
    }
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(&event, FakeEvent::ChildExited { argv, .. } if argv == &["cat"]),
            "cat ended"
        );
    }

    // The token is in the Authorization header of every request and nowhere else in them.
    let bearer = format!("Bearer {sentinel}");
    {
        let execs = lock(&fly.fake.execs);
        assert!(!execs.is_empty());
        for record in execs.iter() {
            assert!(!record.target.contains(&sentinel));
            for (name, value) in &record.headers {
                if name == "authorization" {
                    assert!(value == &bearer);
                } else {
                    assert!(!value.contains(&sentinel), "{name}");
                }
            }
            assert!(
                record
                    .headers
                    .iter()
                    .any(|(name, _)| name == "authorization")
            );
            for (_, payload) in &record.frames {
                assert!(!carries(payload, &sentinel));
            }
        }
    }
    let requests = fly.rest.received_requests().await.unwrap();
    assert!(!requests.is_empty());
    for request in requests {
        assert!(!request.url.as_str().contains(&sentinel));
        assert!(!carries(&request.body, &sentinel));
        assert!(
            request
                .headers
                .get("authorization")
                .is_some_and(|value| value.as_bytes() == bearer.as_bytes())
        );
    }

    drop(stream);
    let (mut killed, mut exited) = (false, false);
    while !(killed && exited) {
        match events.recv().await.unwrap() {
            FakeEvent::KillReceived { argv } if argv == ["cat"] => killed = true,
            FakeEvent::ChildExited { argv, .. } if argv == ["cat"] => exited = true,
            _ => {}
        }
    }
    drop(control.stdin.take());
    control.wait().unwrap();
    for mut shell in shells {
        drop(shell.child.stdin.take());
        shell.child.wait().unwrap();
    }

    assert_nothing_echoed(&sentinel).await;
}

/// A provider that sends the sentinel back in every place a diagnostic could take it from
/// gets it into no error and no log line.
async fn assert_nothing_echoed(sentinel: &str) {
    // Neither half is unique to the prefix: each holds a part of the uuid.
    let (first, second) = sentinel.split_at(sentinel.len() - 18);
    let mut errors: Vec<CloudError> = Vec::new();
    let mut printed = Vec::new();

    for written in encodings(sentinel) {
        // Over the socket: stderr in two parts, a close reason, a refused upgrade.
        let mut rig = rig(true);
        let (mut stream, mut session) = rig.open().await;
        session.send(&stream_message(2, first.as_bytes())).await;
        session.send(&stream_message(2, second.as_bytes())).await;
        session.send(&stream_message(2, written.as_bytes())).await;
        session.send(&exit(0)).await;
        stream.stdout.read_to_end(&mut printed).await.unwrap();
        stream.control.wait().await.unwrap();

        let (mut stream, mut session) = rig.open().await;
        session
            .send(&close(1011, &written.as_bytes()[..100.min(written.len())]))
            .await;
        stream.stdout.read_to_end(&mut printed).await.unwrap();
        printed.extend(format!("{:?}", stream.control.wait().await).into_bytes());

        let exec = rig.start(ExecSpec::new(["true"]).unwrap());
        let mut session = rig.sessions.recv().await.unwrap();
        let body = format!(r#"{{"error":{{"code":"{written}","message":"{written}"}}}}"#);
        session.send(&http_answer(401, "", &body)).await;
        errors.push(exec.await.unwrap().unwrap_err());

        // Over REST: an error body and an error event.
        let server = MockServer::start().await;
        let event = json!({"type": "error", "error": written, "message": written});
        Mock::given(any())
            .and(wiremock::matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!("{event}\n")))
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(500).set_body_string(body))
            .mount(&server)
            .await;
        let (credentials, _store) = credentials("test-token-value");
        let rest = provider(
            credentials,
            &server.uri(),
            Arc::clone(&rig.connector) as Arc<dyn WsConnect>,
            "/base".into(),
            None,
        );
        let env = cloud::EnvironmentId::new("box");
        errors.push(rest.sleep(&env).await.unwrap_err());
        errors.push(rest.destroy(&env).await.unwrap_err());
        errors.push(rest.list().await.unwrap_err());
        errors.push(rest.spend_limit(&env).await.unwrap_err());
        let query = UsageQuery {
            environment: Some(env),
            start: SystemTime::UNIX_EPOCH,
        };
        errors.push(rest.usage(&query).await.unwrap_err());
    }

    for error in &errors {
        printed.extend(format!("{error}\n{error:?}\n{error:#?}\n").into_bytes());
    }
    let logs = captured();
    for canary in [
        "canary-log-hyper",
        "canary-log-rustls",
        "canary-log-cloud",
        "canary-log-fastwebsockets",
        "canary-tracing",
        "fly refused the exec",
    ] {
        assert!(logs.contains(canary), "{canary}");
    }
    for hidden in encodings(sentinel)
        .into_iter()
        .chain(encodings(first))
        .chain(encodings(second))
    {
        assert!(!logs.contains(&hidden), "a log line holds it");
        assert!(!carries(&printed, &hidden), "an output or error holds it");
    }
}
