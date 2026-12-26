//! Where a command line goes: the same words the `evorch` CLI was given (without the program
//! name). The CLI only hands over command lines of these five commands; anything else is
//! the usage of the command it names.
use std::process::ExitCode;

pub mod benchmark;
pub mod cloud;
pub mod eval;
pub mod inspect;
pub mod maintenance;

/// The tool `argv` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// `evorch eval clean ...`
    EvalClean,
    /// `evorch maintenance <anything but backfill-events>`
    Maintenance,
    Inspect,
    Benchmark,
    /// `evorch cloud ...`
    Cloud,
    /// Not a command of this tool.
    Unknown,
}

/// The tool `argv` (without the program name) names.
pub fn route(argv: &[String]) -> Route {
    match argv.first().map(String::as_str) {
        Some("benchmark") => Route::Benchmark,
        Some("cloud") => Route::Cloud,
        Some("maintenance") => Route::Maintenance,
        Some("inspect") => Route::Inspect,
        Some("eval") if argv.get(1).map(String::as_str) == Some("clean") => Route::EvalClean,
        _ => Route::Unknown,
    }
}

/// Run the command `argv` names and return its exit code.
pub fn dispatch(argv: Vec<String>) -> ExitCode {
    match route(&argv) {
        Route::EvalClean => eval::main(argv),
        Route::Maintenance => maintenance::main(argv),
        Route::Inspect => inspect::main(argv),
        Route::Benchmark => benchmark::main(argv),
        Route::Cloud => cloud::main(argv),
        Route::Unknown => {
            eprintln!(
                "evorch-offline runs `evorch maintenance`, `inspect`, `eval clean`, `benchmark` \
                 and `cloud`; it is started by `evorch`, not by hand"
            );
            ExitCode::from(1)
        }
    }
}

/// Print `result` as pretty JSON and succeed, or print the error and exit 1.
fn print_json(result: Result<serde_json::Value, String>) -> ExitCode {
    match result
        .and_then(|value| serde_json::to_string_pretty(&value).map_err(|error| error.to_string()))
    {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(1)
        }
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
    fn each_command_line_goes_to_its_tool() {
        assert_eq!(route_of(&["eval", "clean", "--dry-run"]), Route::EvalClean);
        assert_eq!(route_of(&["inspect", "--db", "x"]), Route::Inspect);
        assert_eq!(route_of(&["benchmark"]), Route::Benchmark);
        assert_eq!(route_of(&["cloud", "token", "status"]), Route::Cloud);
        assert_eq!(route_of(&["maintenance", "vacuum"]), Route::Maintenance);
        assert_eq!(route_of(&["maintenance"]), Route::Maintenance);
        // The core's commands are not this tool's.
        assert_eq!(route_of(&["eval", "run"]), Route::Unknown);
        assert_eq!(route_of(&["eval"]), Route::Unknown);
        assert_eq!(route_of(&["run"]), Route::Unknown);
        assert_eq!(route_of(&[]), Route::Unknown);
    }
}
