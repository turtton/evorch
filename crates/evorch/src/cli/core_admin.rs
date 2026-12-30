//! `evorch core …`: manage the running core (status, clean stop, recovery).
//!
//! The management CLI is a client of a core that is already running. It never
//! starts one (no core means exit 1), never opens the database and has no
//! runtime of its own beyond the one that drives its requests.
//!
//! * `restart status` – read.
//! * `stop [--yes]` – request a clean stop. Without `--yes` a terminal is asked;
//!   without either nothing is sent.
//!
//! * `quarantine list|show ID|discard ID [--yes]` and `graphs list|show ID|release ID
//!   [--yes]|resume ID [--yes]` – recover what a restart left behind (Q1/Q2). A
//!   change is bound to the detail the core just gave, needs a confirmation and
//!   goes out once.
//!
//! Exit codes: 0 done, 1 failure (including "no core is running"), 130 the
//! person pressed Ctrl-C: only the wait ended; nothing was cancelled or stopped.
//!
//! [`main`] is wired to the `core` route; [`run`] is what the end-to-end tests
//! call.
mod args;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod describe;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod flow;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod interrupt;

pub use args::{AdminCommand, GraphsOp, ParseError, QuarantineOp, parse};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub use flow::{AdminEnv, run};

use std::process::ExitCode;

/// Run the command line (`core …`, with or without the leading `core`).
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub fn main(argv: Vec<String>) -> ExitCode {
    use super::core_client::exit;
    let parsed = match parse(&argv) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{error}");
            return exit::code(exit::FAILURE);
        }
    };
    let runtime = match super::async_runtime() {
        Ok(runtime) => runtime,
        Err(code) => return code,
    };
    let code = runtime.block_on(interrupt::run_process(parsed));
    exit::code(code)
}

#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
pub fn main(argv: Vec<String>) -> ExitCode {
    let _ = argv;
    eprintln!("core management is only available on Linux and Apple Silicon Macs");
    ExitCode::from(1)
}
