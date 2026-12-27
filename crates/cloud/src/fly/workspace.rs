//! The directory a command runs in.
//!
//! The documentation does not say what exec does with a `dir` that is not there, so it is
//! checked by a command of its own before the command that was asked for.

use std::path::Path;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::time::timeout;
use url::Url;

use super::ws::{Endpoint, SessionKind};
use crate::token::Token;
use crate::{CloudError, ExecOutcome, ExecStream, Op, RelPath};

/// Where commands and uploads of an environment are rooted.
const ROOT: &str = "/home/sprite/workspace";
const MAX_DIRECTORY: usize = 4096;
/// Neither `mkdir` nor `test` prints anything.
const MAX_OUTPUT: usize = 4096;
/// A safety valve: a check that does not end is not a confirmed check, and there is no event
/// to wait on instead.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// The workspace root of the sprite `name`. `base` replaces the home directory only for a
/// local fake.
pub(super) fn root(base: Option<&Path>, name: &str) -> Result<String, CloudError> {
    let Some(base) = base else {
        return Ok(ROOT.to_owned());
    };
    base.join(name)
        .join("workspace")
        .into_os_string()
        .into_string()
        .map_err(|_| CloudError::InvalidInput {
            what: "working directory",
        })
}

/// The absolute directory of `cwd` under `root`.
pub(super) fn directory(root: &str, cwd: Option<&RelPath>) -> Result<String, CloudError> {
    let directory = cwd.map_or_else(|| root.to_owned(), |cwd| format!("{root}/{}", cwd.as_str()));
    if directory.len() > MAX_DIRECTORY {
        return Err(CloudError::InvalidInput {
            what: "working directory",
        });
    }
    Ok(directory)
}

/// The command that makes the root, or that checks the directory the caller asked for.
pub(super) fn check(root: &str, cwd: Option<&str>) -> Vec<String> {
    let argv: &[&str] = match cwd {
        None => &["mkdir", "-p", "--", root],
        Some(cwd) => &["test", "-d", cwd],
    };
    argv.iter().map(|argument| (*argument).to_owned()).collect()
}

/// Runs the check at `url`. `asked` says whether the caller chose the directory.
///
/// Only `Ok` allows the command to be sent. The command itself never started, so no error
/// here is an unknown outcome.
pub(super) async fn prepare(
    endpoint: &Endpoint,
    url: &Url,
    token: &Token,
    asked: bool,
) -> Result<(), CloudError> {
    let unconfirmed = || CloudError::NotConfirmed { op: Op::Exec };
    let checked = async {
        let opened = endpoint.open(url, token, SessionKind::Prepare).await;
        let ExecStream {
            stdin,
            stdout,
            mut control,
        } = opened.map_err(|error| match error {
            // Not sent, or refused.
            CloudError::InvalidInput { .. }
            | CloudError::Unreachable { .. }
            | CloudError::Unauthorized { .. }
            | CloudError::NotFound { .. }
            | CloudError::RateLimited { .. }
            | CloudError::Provider { .. } => error,
            _ => unconfirmed(),
        })?;
        drop(stdin);
        let mut output = Vec::new();
        let read = stdout
            .take(MAX_OUTPUT as u64 + 1)
            .read_to_end(&mut output)
            .await;
        if read.is_err() || output.len() > MAX_OUTPUT {
            control.kill()?;
            return Err(unconfirmed());
        }
        match control.wait().await? {
            ExecOutcome::Exited(0) => Ok(()),
            ExecOutcome::Exited(1) if asked => Err(CloudError::InvalidInput {
                what: "working directory",
            }),
            _ => Err(unconfirmed()),
        }
    };
    // Running out of time drops the stream, which ends the session.
    timeout(CHECK_TIMEOUT, checked)
        .await
        .unwrap_or_else(|_| Err(unconfirmed()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_are_joined_to_the_fixed_root() {
        let root = root(None, "name").unwrap();
        assert_eq!(root, "/home/sprite/workspace");
        assert_eq!(directory(&root, None).unwrap(), root);
        let cwd = RelPath::new("a b/-c").unwrap();
        assert_eq!(
            directory(&root, Some(&cwd)).unwrap(),
            "/home/sprite/workspace/a b/-c"
        );
        let longest = "a".repeat(MAX_DIRECTORY - root.len() - 1);
        assert!(directory(&root, Some(&RelPath::new(longest.clone()).unwrap())).is_ok());
        let over = RelPath::new(format!("{longest}a")).unwrap();
        assert!(directory(&root, Some(&over)).is_err());
        assert_eq!(
            super::root(Some(Path::new("/base")), "name").unwrap(),
            Path::new("/base")
                .join("name")
                .join("workspace")
                .to_str()
                .unwrap()
        );
    }

    #[test]
    fn the_check_makes_the_root_or_tests_the_chosen_directory() {
        assert_eq!(check("/r", None), ["mkdir", "-p", "--", "/r"]);
        assert_eq!(check("/r", Some("/r/-")), ["test", "-d", "/r/-"]);
    }
}
