//! `evorch-gui`: the window of the single evorch core.
//!
//! The GUI is only ever a client of the core of a configuration directory: it
//! connects to that core, or starts the `evorch-core` installed beside this
//! executable, and it never opens the database, a runtime or an ownership
//! socket itself. The embedded runtime that existed before the single core
//! (`--legacy-embedded`, `--demo` and the options that configured it) is gone;
//! its options are refused before anything is started.
use std::path::PathBuf;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, thiserror::Error)]
enum GuiError {
    #[error("argument error: {0}")]
    Arguments(String),
    #[error("start-up failed: {0}")]
    Startup(String),
    #[error("start-up failed: update handoff: {0}")]
    UpdateHandoff(#[from] std::io::Error),
}

#[derive(Debug, PartialEq, Eq)]
struct Arguments {
    config_dir: Option<PathBuf>,
    window_title: String,
    /// Set by the window an update replaces: the descriptor to report on and the pid of the
    /// core it started. Both or neither.
    handoff: Option<(i32, u32)>,
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Help,
    Run(Arguments),
}

/// Options of the embedded runtime that this build no longer has. They are named in
/// the error instead of being read as something else or ignored.
const REMOVED_OPTIONS: [&str; 6] = [
    "--demo",
    "--legacy-embedded",
    "--settings",
    "--layout",
    "--save-layout",
    "--state",
];

fn parse_arguments() -> Result<Request, GuiError> {
    parse_arguments_from(std::env::args().skip(1))
}

fn parse_arguments_from(mut values: impl Iterator<Item = String>) -> Result<Request, GuiError> {
    let mut arguments = Arguments {
        config_dir: None,
        window_title: String::from("evorch"),
        handoff: None,
    };
    let (mut handoff_fd, mut expected_core) = (None, None);
    while let Some(argument) = values.next() {
        match argument.as_str() {
            // The core client has been the only mode since 19a; the flag changes nothing.
            "--core-client" => {}
            "--config-dir" => {
                arguments.config_dir = Some(values.next().map(PathBuf::from).ok_or_else(|| {
                    GuiError::Arguments(String::from("--config-dir requires a path"))
                })?);
            }
            "--window-title" => {
                arguments.window_title = values.next().ok_or_else(|| {
                    GuiError::Arguments(String::from("--window-title requires a value"))
                })?;
            }
            "--update-handoff-fd" => {
                handoff_fd = Some(number(values.next(), "--update-handoff-fd")?);
            }
            "--expect-core-pid" => {
                expected_core = Some(number(values.next(), "--expect-core-pid")?);
            }
            "--help" | "-h" => return Ok(Request::Help),
            removed if REMOVED_OPTIONS.contains(&removed) => {
                return Err(GuiError::Arguments(format!(
                    "{removed} belonged to the embedded runtime, which no longer exists: \
                     evorch-gui is a client of the evorch core (see --help)"
                )));
            }
            unknown => return Err(GuiError::Arguments(format!("unknown option: {unknown}"))),
        }
    }
    arguments.handoff = match (handoff_fd, expected_core) {
        (Some(fd), Some(pid)) => Some((
            i32::try_from(fd)
                .map_err(|_| GuiError::Arguments("--update-handoff-fd is out of range".into()))?,
            pid,
        )),
        (None, None) => None,
        _ => {
            return Err(GuiError::Arguments(
                "--update-handoff-fd and --expect-core-pid go together".into(),
            ));
        }
    };
    Ok(Request::Run(arguments))
}

fn number(value: Option<String>, option: &str) -> Result<u32, GuiError> {
    value
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| GuiError::Arguments(format!("{option} requires a number")))
}

fn print_help() {
    println!(
        r#"Usage: evorch-gui [--config-dir PATH] [--window-title <text>]

--config-dir PATH      The configuration directory of the core to use.
--window-title <text>  Set the window title (default: evorch).

evorch-gui is a client of the single evorch core: it connects to the core of the
configuration directory, or starts the evorch-core installed beside this
executable, and it never opens the database or a runtime itself. When the core
cannot be reached or started the window says so. The configuration directory is
--config-dir, then EVORCH_CONFIG_DIR, then the user configuration directory.
--core-client is accepted and changes nothing.

Closing the window ends only the client: the core and the runs it manages keep
going.

The embedded runtime options (--demo, --legacy-embedded, --settings, --layout,
--save-layout, --state) were removed and are refused."#
    );
}

fn run(arguments: Arguments) -> Result<(), GuiError> {
    let handoff = arguments
        .handoff
        .map(|(fd, pid)| {
            use gui::core_client::update::handoff::Expect;
            #[cfg(unix)]
            let pipe = Expect::from_fd(fd, pid);
            #[cfg(windows)]
            // SAFETY: before logging, worker threads and any other use of stdin.
            let pipe = unsafe { Expect::from_stdin(fd, pid) };
            pipe
        })
        .transpose()?;
    gui::logging::init();
    let directory = arguments
        .config_dir
        .or_else(|| std::env::var_os("EVORCH_CONFIG_DIR").map(PathBuf::from))
        .or_else(gui::ui_settings::user_config_dir)
        .ok_or_else(|| GuiError::Startup("user config directory is unavailable".into()))?;
    // No fallback: a core that cannot be reached or started ends here (or is shown in
    // the window); there is no runtime in this process to use instead.
    gui::core_client::run_after_update(directory, arguments.window_title, handoff)
        .map_err(GuiError::Startup)
}

fn main() {
    if matches!(std::env::args().nth(1).as_deref(), Some("--help" | "-h"))
        && std::env::args_os().len() == 2
    {
        print_help();
        return;
    }
    // Then the arguments: a refused option has started nothing.
    let arguments = match parse_arguments() {
        Ok(Request::Help) => {
            print_help();
            return;
        }
        Ok(Request::Run(arguments)) => arguments,
        Err(error) => {
            eprintln!("evorch-gui: {error}");
            std::process::exit(1);
        }
    };
    let result = run(arguments);
    gui::logging::flush();
    if let Err(error) = result {
        eprintln!("evorch-gui: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{Arguments, GuiError, Request, parse_arguments_from};

    fn parse(values: &[&str]) -> Result<Request, GuiError> {
        parse_arguments_from(values.iter().map(|value| String::from(*value)))
    }

    #[test]
    fn the_client_options_are_read_and_nothing_else_is_needed() {
        assert_eq!(
            parse(&[]).unwrap(),
            Request::Run(Arguments {
                config_dir: None,
                window_title: "evorch".into(),
                handoff: None,
            })
        );
        assert_eq!(
            parse(&[
                "--core-client",
                "--config-dir",
                "/tmp/c",
                "--window-title",
                "t"
            ])
            .unwrap(),
            Request::Run(Arguments {
                config_dir: Some("/tmp/c".into()),
                window_title: "t".into(),
                handoff: None,
            })
        );
        assert_eq!(parse(&["--help"]).unwrap(), Request::Help);
        assert_eq!(parse(&["-h"]).unwrap(), Request::Help);
    }

    #[test]
    fn a_failed_handoff_preserves_its_io_cause() {
        use std::error::Error;
        let error = GuiError::from(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        let cause = error
            .source()
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap();
        assert_eq!(cause.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(
            error
                .to_string()
                .starts_with("start-up failed: update handoff: ")
        );
    }

    #[test]
    fn the_update_handoff_options_come_together_or_not_at_all() {
        let Ok(Request::Run(arguments)) =
            parse(&["--update-handoff-fd", "7", "--expect-core-pid", "42"])
        else {
            panic!("both options are accepted");
        };
        assert_eq!(arguments.handoff, Some((7, 42)));
        for values in [
            &["--update-handoff-fd", "7"][..],
            &["--expect-core-pid", "42"],
            &["--update-handoff-fd", "x", "--expect-core-pid", "42"],
        ] {
            assert!(
                matches!(parse(values), Err(GuiError::Arguments(_))),
                "{values:?}"
            );
        }
    }

    /// The options of the embedded runtime are errors, not a client run, with or
    /// without their value and whatever else is on the line.
    #[test]
    fn the_embedded_runtime_options_are_refused() {
        for values in [
            &["--demo"][..],
            &["--legacy-embedded"],
            &["--settings", "/tmp/s"],
            &["--layout", "/tmp/l"],
            &["--save-layout", "/tmp/l"],
            &["--state", "/tmp/s"],
            &["--core-client", "--demo"],
            &["--config-dir", "/tmp/c", "--legacy-embedded"],
        ] {
            let Err(GuiError::Arguments(message)) = parse(values) else {
                panic!("{values:?} must be refused");
            };
            assert!(message.contains("embedded runtime"), "{message}");
        }
        assert!(matches!(
            parse(&["--no-such-option"]),
            Err(GuiError::Arguments(message)) if message.contains("unknown option")
        ));
        assert!(parse(&["--config-dir"]).is_err());
        assert!(parse(&["--window-title"]).is_err());
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod heap_tests {
    /// glibc's `struct mallinfo2` (glibc 2.33+), the 64-bit form of what CEF reads.
    #[repr(C)]
    struct MallInfo2 {
        arena: usize,
        ordblks: usize,
        smblks: usize,
        hblks: usize,
        hblkhd: usize,
        usmblks: usize,
        fsmblks: usize,
        uordblks: usize,
        fordblks: usize,
        keepcost: usize,
    }

    unsafe extern "C" {
        fn mallinfo2() -> MallInfo2;
    }

    fn glibc_heap_bytes() -> usize {
        // SAFETY: mallinfo2 only reads allocator statistics and returns them by value.
        let info = unsafe { mallinfo2() };
        info.arena + info.hblkhd
    }

    #[test]
    fn rust_allocations_stay_out_of_the_glibc_heap_cef_measures() {
        const TOTAL: usize = 128 << 20;
        // Small blocks would land in glibc's arena, which never shrinks below its top.
        const BLOCK: usize = 16 << 10;
        let before = glibc_heap_bytes();
        let blocks: Vec<Box<[u8]>> = (0..TOTAL / BLOCK)
            .map(|index| vec![index as u8; BLOCK].into_boxed_slice())
            .collect();
        let grown = glibc_heap_bytes().saturating_sub(before);
        assert_eq!(blocks.len(), TOTAL / BLOCK);
        // Parallel tests may grow glibc a little through SQLite and other C code.
        assert!(
            grown < TOTAL / 4,
            "glibc heap grew by {grown} bytes for {TOTAL} bytes of Rust allocations"
        );
    }
}
