//! `evorch-js-worker`: the sandboxed process that runs `run_js` programs
//! (ADR 0039).
//!
//! It speaks the JSON Lines protocol of `tools::tools::run_js::protocol` on
//! stdin / stdout and does nothing else: the program it runs can reach the
//! outside world only through `tools.<name>()` requests that evorch answers.
//!
//! It is a package of its own (ADR 0045 19b-C) so that no other executable
//! carries the JS engine. It is never a caller of the process guard and starts
//! no process; it initialises no logging and no panic capture, because its
//! stdout is the protocol and its sandbox shows it nothing else.

#[cfg(target_os = "wasi")]
mod guest;
#[cfg(windows)]
mod interpreter;
#[cfg(target_os = "wasi")]
#[path = "../../tools/src/tools/run_js/protocol.rs"]
mod protocol;
#[cfg(not(windows))]
mod serve;

#[cfg(not(target_os = "wasi"))]
use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    match interpreter::run(include_bytes!(concat!(env!("OUT_DIR"), "/worker.wasm"))) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("isolated JS worker failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "wasi")]
fn main() -> std::io::Result<()> {
    guest::run()
}

#[cfg(unix)]
fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("evorch-js-worker: cannot start the runtime: {error}");
            return ExitCode::from(1);
        }
    };
    let local = tokio::task::LocalSet::new();
    let input = tokio::io::BufReader::new(tokio::io::stdin());
    match local.block_on(&runtime, serve::serve(input, tokio::io::stdout())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("evorch-js-worker: {error}");
            ExitCode::from(1)
        }
    }
}
