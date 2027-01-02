//! Where a command line goes. [`route`] names the command and [`dispatch`] hands
//! the arguments to it. The CLI is a client of the core (ADR 0045 §20): `run`,
//! `eval run/report`, `reindex-threads`, `maintenance backfill-events` and `core ...`
//! each have a module here and reach the core over the protocol. The local tools that
//! need the database, the runtime or the sandbox in their own process (`maintenance`
//! except `backfill-events`, `inspect`, `eval clean`, `cloud`) are not linked: the
//! CLI replaces itself with the `evorch-offline` executable beside it ([`offline`]).
use std::process::ExitCode;

pub mod backfill;
pub mod config_dir;
pub mod core_admin;
pub mod core_client;
pub mod eval;
pub mod offline;
pub mod reindex;
pub mod run;

pub const USAGE: &str = concat!(
    "usage: evorch <command> [args]\n",
    "\ncommands:\n",
    "  run --project <dir> --role <role> --prompt <text> [options]\n",
    "  eval <run|report|clean> [options]\n",
    "  reindex-threads [options]\n",
    "  maintenance <command> [options]\n",
    "  core <command> [options]\n",
    "  inspect [options]\n",
    "  cloud <command> [options]\n",
);

/// The command a command line asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The `run` subcommand is required: `evorch run --project ...` starts one run;
    /// without `run`, `run::parse` prints usage.
    Run,
    /// `evorch eval run/report`: jobs of the core.
    Eval,
    Reindex,
    /// `evorch maintenance backfill-events`: the online backfill.
    Backfill,
    /// `evorch core ...`: management of a running core.
    CoreAdmin,
    /// `evorch maintenance <anything else>`, `inspect`, `eval clean`, `cloud`: the
    /// local tools, run by `evorch-offline`.
    Offline,
}

/// The command `argv` (without the program name) names.
pub fn route(argv: &[String]) -> Route {
    match argv.first().map(String::as_str) {
        Some("core") => Route::CoreAdmin,
        Some("cloud" | "inspect") => Route::Offline,
        // `backfill-events` is online and must be told apart before the rest of `maintenance`:
        // it never falls back to the offline tool, whether or not a core can be reached.
        Some("maintenance") if argv.get(1).map(String::as_str) == Some("backfill-events") => {
            Route::Backfill
        }
        Some("maintenance") => Route::Offline,
        // `eval clean` removes local workspaces and is told apart before the core's `eval`.
        Some("eval") if argv.get(1).map(String::as_str) == Some("clean") => Route::Offline,
        Some("eval") => Route::Eval,
        Some("reindex-threads") => Route::Reindex,
        _ => Route::Run,
    }
}

/// Run the command `argv` names and return its exit code.
pub fn dispatch(argv: Vec<String>) -> ExitCode {
    if matches!(argv.as_slice(), [arg] if matches!(arg.as_str(), "--help" | "-h")) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    match route(&argv) {
        Route::Run => run::main(argv),
        Route::Eval => eval::main(argv),
        Route::Reindex => reindex::main(argv),
        Route::Backfill => backfill::main(argv),
        Route::CoreAdmin => core_admin::main(argv),
        Route::Offline => offline::exec(argv),
    }
}

/// A multi-thread async runtime, or the exit code that reports why there is none.
fn async_runtime() -> Result<tokio::runtime::Runtime, ExitCode> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            eprintln!("failed to start async runtime: {error}");
            ExitCode::from(1)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_of(args: &[&str]) -> Route {
        route(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn each_command_line_goes_to_its_module() {
        assert_eq!(route_of(&[]), Route::Run);
        assert_eq!(route_of(&["--prompt", "x"]), Route::Run);
        assert_eq!(route_of(&["restart"]), Route::Run);
        assert_eq!(route_of(&["core", "restart", "request"]), Route::CoreAdmin);
        assert_eq!(route_of(&["eval", "run"]), Route::Eval);
        assert_eq!(route_of(&["reindex-threads"]), Route::Reindex);
        assert_eq!(route_of(&["inspect", "--db", "x"]), Route::Offline);
        assert_eq!(route_of(&["cloud", "token", "set"]), Route::Offline);
        assert_eq!(route_of(&["maintenance", "vacuum"]), Route::Offline);
        assert_eq!(route_of(&["maintenance"]), Route::Offline);
        assert_eq!(route_of(&["eval", "clean", "--dry-run"]), Route::Offline);
        assert_eq!(route_of(&["eval"]), Route::Eval);
        assert_eq!(route_of(&["eval", "report"]), Route::Eval);
        assert_eq!(
            route_of(&["maintenance", "backfill-events", "--max-rows", "1"]),
            Route::Backfill
        );
    }
}
