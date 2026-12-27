//! Exec of the fake over in-memory pipes. Nothing is started before the token, the API
//! version, the sprite, the query and the form of the command are all checked.

use std::io;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use cloud::{WsConnect, WsStream};
use sandbox::ledger::ChildKind;
use sandbox::owned::{OwnedChild, OwnedCommand};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;

use super::{
    Action, ExecRecord, Fake, FakeEvent, Request, frame, http_answer, lock, read_frame,
    read_request, session_info, stream_message, switching,
};

pub struct FakeWs(pub Arc<Fake>);

#[async_trait]
impl WsConnect for FakeWs {
    async fn connect(&self) -> io::Result<Box<dyn WsStream>> {
        self.0.connects.fetch_add(1, Ordering::SeqCst);
        {
            let mut fail = lock(&self.0.fail_connect);
            if let Some(left) = fail.as_mut() {
                *left -= 1;
                if *left == 0 {
                    *fail = None;
                    return Err(io::ErrorKind::ConnectionRefused.into());
                }
            }
        }
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve(Arc::clone(&self.0), far));
        Ok(Box::new(near))
    }
}

/// A request that passed every check.
struct Command {
    name: String,
    argv: Vec<String>,
    env: Vec<(String, String)>,
    directory: Option<String>,
}

const ALLOWED: [&str; 9] = [
    "mkdir", "test", "rm", "sh", "cat", "env", "printf", "true", "tail",
];

fn within(path: &str, root: &str) -> bool {
    let below = path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'));
    below && path.split('/').all(|part| part != "..")
}

/// `./` followed by directories and the name `mktemp` is asked for.
fn is_temporary(path: &str) -> bool {
    let Some(path) = path.strip_prefix("./") else {
        return false;
    };
    let mut parts: Vec<&str> = path.split('/').collect();
    let file = parts.pop().unwrap_or_default();
    parts.iter().all(|part| !part.is_empty() && *part != "..")
        && file.strip_prefix(".evorch-upload.").is_some_and(|suffix| {
            suffix.len() == 10 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

fn check(fake: &Fake, request: &Request) -> Result<Command, (u16, &'static str)> {
    if request.header("authorization") != Some(&format!("Bearer {}", fake.token)) {
        return Err((401, "unauthorized"));
    }
    if request.header("sprites-api-version") != Some("2026-12-01") {
        return Err((400, "invalid_version"));
    }
    let segments: Vec<&str> = request.path.trim_matches('/').split('/').collect();
    let ("GET", ["v1", "sprites", name, "exec"]) = (request.method.as_str(), segments.as_slice())
    else {
        return Err((404, "unknown_route"));
    };
    match lock(&fake.sprites).get(*name) {
        None => return Err((404, "not_found")),
        Some(sprite) if !sprite.running || sprite.deleting => return Err((409, "not_running")),
        Some(_) => {}
    }
    let bad = (400, "bad_request");
    if request
        .query
        .iter()
        .any(|(key, _)| !["cmd", "env", "dir", "tty"].contains(&key.as_str()))
        || request.values("tty") != ["false"]
        || request.values("dir").len() > 1
    {
        return Err(bad);
    }
    let argv = request.values("cmd");
    let directory = request.values("dir").pop();
    let program = argv.first().map(String::as_str).unwrap_or_default();
    if !ALLOWED.contains(&program) {
        return Err(bad);
    }
    let root = fake.workspace(name).to_string_lossy().into_owned();
    let inside = directory
        .as_deref()
        .is_some_and(|directory| within(directory, &root));
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let formed = match words.as_slice() {
        ["mkdir", "-p", "--", path] => directory.is_none() && *path == root,
        ["test", "-d", path] => directory.is_none() && within(path, &root),
        ["rm", "-f", "--", path] => directory.as_deref() == Some(&root) && is_temporary(path),
        ["mkdir" | "test" | "rm", ..] => false,
        _ => inside,
    };
    if !formed {
        return Err(bad);
    }
    let env = request
        .values("env")
        .iter()
        .map(|entry| {
            entry
                .split_once('=')
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(bad)?;
    Ok(Command {
        name: (*name).to_owned(),
        argv,
        env,
        directory,
    })
}

async fn serve(fake: Arc<Fake>, mut stream: DuplexStream) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    let command = match check(&fake, &request) {
        Ok(command) => command,
        Err((status, code)) => {
            let body = format!(r#"{{"error":{{"code":"{code}"}}}}"#);
            let _ = stream.write_all(&http_answer(status, "", &body)).await;
            return;
        }
    };
    let index = {
        let mut execs = lock(&fake.execs);
        execs.push(ExecRecord {
            target: request.target.clone(),
            headers: request.headers.clone(),
            argv: command.argv.clone(),
            pid: None,
            frames: Vec::new(),
        });
        execs.len() - 1
    };
    fake.event(FakeEvent::RequestReceived {
        argv: command.argv.clone(),
    });
    let action = lock(&fake.hook)
        .as_ref()
        .map_or(Action::Normal, |hook| hook(index + 1, &command.argv));
    match action {
        Action::Normal => {
            let mut answer = switching(&request);
            answer.extend(session_info());
            if stream.write_all(&answer).await.is_ok() {
                run(&fake, stream, command, index).await;
            }
        }
        Action::CutAfterRequest {
            run_child,
            send_101,
        } => {
            if run_child {
                let mut child = spawn(&fake, &command, false);
                let status = child.wait().await.unwrap();
                fake.event(FakeEvent::ChildExited {
                    argv: command.argv.clone(),
                    code: status.code(),
                });
            }
            if send_101 {
                let _ = stream.write_all(&switching(&request)).await;
            }
        }
    }
}

fn spawn(fake: &Fake, command: &Command, piped: bool) -> OwnedChild {
    let pipe = || if piped { Stdio::piped() } else { Stdio::null() };
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        fake.path_prefix
            .clone()
            .into_iter()
            .chain(std::env::split_paths(&inherited)),
    )
    .unwrap();
    let home = fake.home(&command.name);
    let mut process = OwnedCommand::new(&command.argv[0]);
    process
        .args(&command.argv[1..])
        .env_clear()
        .env("PATH", path)
        .env("HOME", &home)
        .envs(command.env.iter().map(|(name, value)| (name, value)))
        .current_dir(
            command
                .directory
                .as_ref()
                .map_or(home, std::path::PathBuf::from),
        )
        .stdin(pipe())
        .stdout(pipe())
        .stderr(pipe());
    fake.spawns.fetch_add(1, Ordering::SeqCst);
    let admission = fake.ledger.admit().unwrap();
    OwnedChild::spawn_in(
        &admission,
        ChildKind::CloudProvider,
        Some(&command.name),
        &mut process,
    )
    .unwrap()
}

/// Sends what `output` prints as messages of the stream `id`.
async fn forward(mut output: impl AsyncRead + Unpin, id: u8, socket: mpsc::Sender<Vec<u8>>) {
    let mut chunk = vec![0; 16 * 1024];
    while let Ok(read) = output.read(&mut chunk).await {
        if read == 0
            || socket
                .send(stream_message(id, &chunk[..read]))
                .await
                .is_err()
        {
            break;
        }
    }
}

async fn run(fake: &Arc<Fake>, stream: DuplexStream, command: Command, index: usize) {
    let mut child = spawn(fake, &command, true);
    lock(&fake.execs)[index].pid = child.id();
    let group = child.group().clone();
    let mut stdin = child.take_stdin().unwrap();
    let stdout = child.take_stdout().unwrap();
    let stderr = child.take_stderr().unwrap();

    let (mut from_client, mut to_client) = tokio::io::split(stream);
    let (socket, mut outgoing) = mpsc::channel::<Vec<u8>>(4);
    let writer = tokio::spawn(async move {
        while let Some(bytes) = outgoing.recv().await {
            if to_client.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let out = tokio::spawn(forward(stdout, 1, socket.clone()));
    let errors = tokio::spawn(forward(stderr, 2, socket.clone()));
    // Unbounded, so that a kill behind unread input is still seen.
    let (input, mut inputs) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some(data) = inputs.recv().await {
            if stdin.write_all(&data).await.is_err() {
                break;
            }
        }
    });
    let (frames, mut incoming) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(frame) = read_frame(&mut from_client).await {
            if frames.send(Some(frame)).is_err() {
                return;
            }
        }
        let _ = frames.send(None);
    });

    let mut input = Some(input);
    let mut connected = true;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status.unwrap(),
            received = incoming.recv(), if connected => {
                let Some(Some((opcode, payload))) = received else {
                    connected = false;
                    group.kill().unwrap();
                    continue;
                };
                lock(&fake.execs)[index].frames.push((opcode, payload.clone()));
                match (opcode, payload.first()) {
                    (2, Some(0)) => {
                        if let Some(input) = &input {
                            let _ = input.send(payload[1..].to_vec());
                        }
                    }
                    (2, Some(4)) => input = None,
                    (1, _) if payload == br#"{"type":"signal","signal":"KILL"}"# => {
                        fake.event(FakeEvent::KillReceived { argv: command.argv.clone() });
                        group.kill().unwrap();
                    }
                    (8, _) => group.kill().unwrap(),
                    (9, _) => {
                        let _ = socket.send(frame(10, &payload)).await;
                    }
                    _ => {}
                }
            }
        }
    };
    fake.event(FakeEvent::ChildExited {
        argv: command.argv.clone(),
        code: status.code(),
    });
    drop(input);
    if connected {
        let _ = out.await;
        let _ = errors.await;
        if let Some(code) = status.code().and_then(|code| u8::try_from(code).ok()) {
            let _ = socket.send(super::exit(code)).await;
        }
    } else {
        out.abort();
        errors.abort();
    }
    drop(socket);
    // Keeps the connection until the client has answered the close.
    if connected {
        while let Some(Some(frame)) = incoming.recv().await {
            lock(&fake.execs)[index].frames.push(frame);
        }
    }
    let _ = writer.await;
}
