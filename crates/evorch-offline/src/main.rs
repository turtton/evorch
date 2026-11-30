//! `evorch-offline`: the executable behind `evorch maintenance` (all but `backfill-events`),
//! `evorch inspect`, `evorch eval clean` and `evorch benchmark`. It takes the same command
//! line `evorch` was given (`evorch-offline maintenance vacuum --db ...`); `evorch` replaces
//! itself with this program, so arguments, standard streams, signals and exit status are the
//! ones of the original invocation.

use std::process::ExitCode;

fn main() -> ExitCode {
    // This process opens databases and starts the benchmark's runtime, so it is a caller of
    // the process guard: its own executable is bound to the installed bundle before anything
    // else happens, and a missing or mismatching bundle stops it here (no variable
    // overrides this).
    if sandbox::owned::bind_installed("offline").is_err() {
        eprintln!("evorch: process guard bundle validation failed");
        return ExitCode::FAILURE;
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    // Panicking runs then report where they panicked, not only the payload.
    runtime::panic_capture::install();

    evorch_offline::cli::dispatch(std::env::args().skip(1).collect())
}
