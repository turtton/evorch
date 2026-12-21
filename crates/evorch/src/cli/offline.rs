//! The local tools that run in `evorch-offline` (ADR 0045 19b-C): `evorch maintenance`
//! (all but `backfill-events`), `evorch inspect`, `evorch eval clean` and `evorch benchmark`.
//!
//! `evorch` does not link them. It replaces itself with the `evorch-offline` executable
//! beside it (`exec`, not spawn-and-wait), so the arguments, the working directory, the
//! standard streams, the signals and the exit status are the ones of the original invocation,
//! and a lock the tool holds is the lock of the process the caller started: killing it
//! releases the lock. On Windows the launcher waits with a kill-on-close job instead.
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

/// `execve(helper, [helper, argv...], environ)`, the way `Command::exec` starts a program but
/// without `execvp`: with a slash in the path glibc's `execvp` runs a file that is executable but
/// not an executable image (`ENOEXEC`) through `/bin/sh`, and that is a shell the CLI promises
/// never to use. Here such a file is an error. The process keeps its PID; the signal state is
/// the one `Command::exec` gives a new program (SIGPIPE, which Rust ignores, back to its default,
/// and no signal blocked). Returns only to say why it could not.
#[cfg(unix)]
fn execve(helper: &Path, argv: &[String]) -> std::io::Error {
    use std::ffi::CString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    fn c_string(bytes: Vec<u8>) -> Result<CString, std::io::Error> {
        CString::new(bytes).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "an argument or an environment variable contains a NUL byte",
            )
        })
    }
    let prepared = (|| -> Result<(CString, Vec<CString>, Vec<CString>), std::io::Error> {
        let program = c_string(helper.as_os_str().as_bytes().to_vec())?;
        let mut args = vec![program.clone()];
        for arg in argv {
            args.push(c_string(arg.clone().into_bytes())?);
        }
        let mut environment = Vec::new();
        for (key, value) in std::env::vars_os() {
            let mut entry: Vec<u8> = key.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            environment.push(c_string(entry)?);
        }
        Ok((program, args, environment))
    })();
    let (program, args, environment) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return error,
    };
    let pointers = |strings: &[CString]| -> Vec<*const libc::c_char> {
        strings
            .iter()
            .map(|string| string.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect()
    };
    let args = pointers(&args);
    let environment = pointers(&environment);
    // SAFETY: `program`, `args` and `environment` are NUL-terminated C strings that outlive the
    // call, and both pointer arrays end with a null pointer. The signal calls take a zeroed,
    // then emptied, signal set that lives on this stack.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
        libc::execve(program.as_ptr(), args.as_ptr(), environment.as_ptr());
    }
    std::io::Error::last_os_error()
}

/// Replace this process with `evorch-offline <argv>`. Returns only to report why it could not.
pub fn exec(argv: Vec<String>) -> ExitCode {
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
    #[cfg(windows)]
    let error = match core_launcher::run_offline_helper(&helper, argv) {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    };
    #[cfg(unix)]
    let error = execve(&helper, &argv);
    eprintln!("evorch: cannot start {}: {error}", helper.display());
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
