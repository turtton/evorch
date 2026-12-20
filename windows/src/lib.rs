//! One invocation per private Core process. No listening port or shared socket.
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use workbench_protocol::{
    framing::{FrameDecoder, decode_payload, encode_frame},
    ids::InvocationId,
    limits::DEFAULT_FRAME_BYTES,
    namespaces::execution::invocation::{InvocationState, InvocationView, StartInvocation},
};
#[path = "../../crates/evorch/src/cli/run_args.rs"]
pub mod args;
pub mod selection;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn receive<T: serde::de::DeserializeOwned>(mut input: impl Read) -> Result<T> {
    let mut decoder = FrameDecoder::new(DEFAULT_FRAME_BYTES);
    let mut buf = [0; 8192];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Err("Core connection closed before a complete frame arrived".into());
        }
        decoder.push(&buf[..n]);
        if let Some(payload) = decoder.next_payload()? {
            return Ok(decode_payload(&payload)?);
        }
    }
}

pub fn send(mut output: impl Write, value: &impl serde::Serialize) -> Result<()> {
    output.write_all(&encode_frame(value, DEFAULT_FRAME_BYTES)?)?;
    output.flush()?;
    Ok(())
}

pub struct Response {
    pub thread: String,
    pub answer: String,
    pub proposal: Option<selection::Proposal>,
}

pub fn run(mut argv: Vec<String>, model: Option<String>) -> Result<Response> {
    // Windows-only option before all shared flags. Never scan prompt values for options.
    let file = if argv.get(1).is_some_and(|s| s == "--file") && argv.len() >= 3 {
        Some(argv.drain(1..3).nth(1).unwrap())
    } else {
        None
    };
    let mut args = args::parse_args(argv.into_iter())?;
    let worker =
        args.role == workbench_protocol::namespaces::execution::invocation::InvocationRole::Worker;
    let selection = file
        .map(|path| selection::Selection::load(&args.project_root, std::path::Path::new(&path)))
        .transpose()?;
    if let Some(selected) = &selection {
        selected.attach(&mut args.prompt, worker);
    }
    let request = StartInvocation {
        invocation: InvocationId::new(uuid::Uuid::new_v4().to_string())?,
        project_root: args
            .project_root
            .into_os_string()
            .into_string()
            .map_err(|_| "invalid project path")?,
        prompt: args.prompt,
        role: args.role,
        thread: args.thread,
    };
    request.validate()?;
    let core = std::env::current_exe()?
        .with_file_name(format!("evorch-core{}", std::env::consts::EXE_SUFFIX));
    let mut command = Command::new(core);
    if let Some(dir) = args.user_config_dir {
        command.env("EVORCH_HISTORY_DIR", std::path::absolute(dir)?);
    } else {
        command.env_remove("EVORCH_HISTORY_DIR");
    }
    if let Some(model) = model {
        command.env("EVORCH_MODEL", model);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot launch sibling evorch-core: {e}"))?;
    // Hold stdin open until the reply. EOF tells Core that its client has gone away.
    let mut input = child.stdin.take().unwrap();
    let exchange = send(&mut input, &request)
        .and_then(|()| receive::<InvocationView>(child.stdout.take().unwrap()));
    drop(input); // EOF acknowledges the reply and releases the Core monitor.
    if exchange.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let reply = exchange?;
    reply.validate()?;
    if !status.success() || reply.invocation != request.invocation {
        return Err("invalid Core response".into());
    }
    match reply.state {
        InvocationState::Succeeded => reply
            .final_text
            .map(|answer| {
                let proposal = selection
                    .filter(|_| worker)
                    .and_then(|s| s.preview(&answer).ok());
                Response {
                    thread: reply.thread.as_str().to_owned(),
                    answer,
                    proposal,
                }
            })
            .ok_or_else(|| "missing final text".into()),
        _ => Err(reply.detail.unwrap_or_else(|| "run failed".into()).into()),
    }
}
