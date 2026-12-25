//! `evorch core restart …`: manage the running core's safe restart.
//!
//! The management CLI is a client of a core that is already running. It never
//! starts one (no core means exit 1), never opens the database and has no
//! runtime of its own beyond the one that drives its requests.
//!
//! * `restart targets` / `restart status` – read.
//! * `restart request [--target ID] [--yes] [--no-wait] [--interrupt-on-timeout]` –
//!   ask for a restart. The target defaults to `current`. Without `--yes` a terminal
//!   is asked; without either nothing is sent. `--yes` only skips the question: it
//!   never turns `--interrupt-on-timeout` on.
//!
//!   `--interrupt-on-timeout` (off by default): when the natural wait for safe points
//!   ends, wait at most 30 seconds more and try to interrupt what still holds the
//!   restart up. Without it, the natural wait ending cancels the restart and the old
//!   core accepts work again. With it, an end of the extra wait before the state is
//!   captured also cancels and reopens; after capture began the restart fails closed.
//!   It never kills a shell or PTY job, an MCP call or a `run_js` that was already
//!   dispatched: only a tool call proven not to have been dispatched is settled, once,
//!   under its original call ID. While it waits, the command prints what holds the
//!   restart up (runs, tool calls, jobs) and, when the old core reopens, what to do.
//! * `restart cancel` – turn a restart that is not yet captured back.
//! * `restart interrupt (--blocker N | --run ID) [--yes]` – interrupt one
//!   shell that holds the restart up, after confirming exactly it.
//!
//! * `quarantine list|show ID|discard ID [--yes]` and `graphs list|show ID|release ID
//!   [--yes]|resume ID [--yes]` – recover what a restart left behind (Q1/Q2). A
//!   change is bound to the detail the core just gave, needs a confirmation and
//!   goes out once. A refused `restart request` names the undisposed graphs.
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

/// Run the command line (`core restart …`, with or without the leading `core`).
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
