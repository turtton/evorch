//! The local tools that run in `evorch-offline` (ADR 0045 19b-C): `evorch maintenance`
//! (all but `backfill-events`), `evorch inspect`, `evorch eval clean` and `evorch benchmark`.
//!
//! `evorch` does not link them. It replaces itself with the `evorch-offline` executable
//! beside it (`exec`, not spawn-and-wait), so the arguments, the working directory, the
//! standard streams, the signals and the exit status are the ones of the original invocation,
//! and a lock the tool holds is the lock of the process the caller started: killing it
//! releases the lock.
//!
//! The helper is found only beside the running executable (symlinks resolved, as
//! `current_exe` does): there is no `PATH` search, no shell, no other program of the same
//! name and no embedded copy to fall back to. A helper that is missing or cannot be started
//! is said on stderr with exit code 1.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The file name of the helper (without the platform's suffix).
pub const HELPER_NAME: &str = "evorch-offline";

/// The helper beside `current`, if it is a file.
fn helper_beside(current: &Path) -> Result<PathBuf, String> {
    let name = format!("{HELPER_NAME}{}", std::env::consts::EXE_SUFFIX);
    let helper = current.with_file_name(&name);
    if helper.is_file() {
        Ok(helper)
    } else {
        Err(format!(
            "evorch: cannot run this command: {} does not exist; \
             the installation is incomplete (`{name}` must be installed beside `evorch`)",
            helper.display()
        ))
    }
}

/// Replace this process with `evorch-offline <argv>`. Returns only to report why it could not.
#[cfg(unix)]
pub fn exec(argv: Vec<String>) -> ExitCode {
    use std::os::unix::process::CommandExt;

    let current = match std::env::current_exe() {
        Ok(current) => current,
        Err(error) => {
            eprintln!("evorch: cannot locate the running executable: {error}");
            return ExitCode::from(1);
        }
    };
    let helper = match helper_beside(&current) {
        Ok(helper) => helper,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(1);
        }
    };
    let error = std::process::Command::new(&helper).args(argv).exec();
    eprintln!("evorch: cannot start {}: {error}", helper.display());
    ExitCode::from(1)
}

#[cfg(not(unix))]
pub fn exec(argv: Vec<String>) -> ExitCode {
    let _ = argv;
    eprintln!("evorch: this command is only available on Unix");
    ExitCode::from(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_is_the_file_beside_the_running_executable() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("evorch");
        let helper = directory
            .path()
            .join(format!("{HELPER_NAME}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&current, b"").unwrap();
        std::fs::write(&helper, b"").unwrap();

        assert_eq!(helper_beside(&current).unwrap(), helper);
    }

    #[test]
    fn a_missing_helper_is_an_error_that_names_where_it_was_looked_for() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("evorch");
        std::fs::write(&current, b"").unwrap();

        let error = helper_beside(&current).unwrap_err();

        assert!(error.contains(HELPER_NAME), "{error}");
        assert!(
            error.contains(&directory.path().display().to_string()),
            "{error}"
        );
        // A directory of that name is not a helper either.
        std::fs::create_dir(directory.path().join(HELPER_NAME)).unwrap();
        assert!(helper_beside(&current).is_err());
    }
}
