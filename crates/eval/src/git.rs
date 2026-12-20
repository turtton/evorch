//! Git for preparing and measuring replay workspaces.
//!
//! Like the start-state capture, inherited `GIT_*` variables are dropped and
//! nothing prompts, runs hooks or fsmonitor. System and global config are
//! disabled. Clone preparation and measurement also ignore implicit per-user
//! attributes, but keep repository config and attributes. Measurement runs
//! in a network-isolated sandbox so repository-defined Git helpers cannot
//! use the host's environment or filesystem access.

use sandbox::owned::{OwnedCommand, OwnedSession};
#[cfg(windows)]
pub(crate) mod windows;
use sandbox::{CommandSpec, Sandbox};
use std::path::Path;
use std::process::Stdio;
#[cfg(windows)]
pub(crate) use windows::user_config;

const ENV: [(&str, &str); 3] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("LC_ALL", "C"),
];
const ISOLATED_CONFIG_ENV: [(&str, &str); 2] = [
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
];
const OPTIONS: [&str; 6] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.excludesFile=/dev/null",
];

#[derive(Debug, thiserror::Error)]
#[error("git {command} failed: {detail}")]
pub struct GitError {
    command: String,
    detail: String,
}

#[cfg(not(windows))]
fn clean_command(dir: &Path, program: &str) -> OwnedCommand {
    let mut command = OwnedCommand::new(program);
    command.remove_inherited_git_environment();
    command
        .envs(ENV)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Runs to completion under a guard-owned group, collecting both streams.
fn output(command: &mut OwnedCommand) -> std::io::Result<std::process::Output> {
    OwnedSession::spawn(command)?.output(None)
}

#[cfg(not(windows))]
fn hardened_host_command(dir: &Path, program: &str) -> OwnedCommand {
    let mut command = clean_command(dir, program);
    command.envs(ISOLATED_CONFIG_ENV);
    command
}

#[cfg(not(windows))]
fn clone_preparation_command(dir: &Path, program: &str) -> OwnedCommand {
    let mut command = hardened_host_command(dir, program);
    // GIT_CONFIG_GLOBAL does not govern the implicit per-user attributes
    // file. Ignore it when preparing the clone's worktree, not when reading
    // or fetching the source repository, whose config may include ~/ paths.
    command.env_remove("HOME").env_remove("XDG_CONFIG_HOME");
    command
}

fn finish(
    arguments: &[&str],
    output: std::io::Result<std::process::Output>,
) -> Result<Vec<u8>, GitError> {
    let fail = |detail: String| GitError {
        command: arguments.join(" "),
        detail,
    };
    let output = output.map_err(|error| fail(error.to_string()))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(fail(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Execution<'a> {
    #[cfg(not(windows))]
    Host,
    #[cfg(not(windows))]
    ClonePreparation,
    #[cfg(windows)]
    Prepared(&'a windows::Git),
    Sandboxed(&'a dyn Sandbox),
}

impl Execution<'_> {
    fn run_command(
        self,
        dir: &Path,
        program: &str,
        args: &[&str],
        description: &[&str],
    ) -> Result<Vec<u8>, GitError> {
        let mut command = match self {
            #[cfg(windows)]
            Self::Prepared(_) => {
                return Err(GitError {
                    command: description.join(" "),
                    detail: "a prepared repository cannot run shell scripts".into(),
                });
            }
            #[cfg(not(windows))]
            Self::Host | Self::ClonePreparation => {
                let mut command = if matches!(self, Self::ClonePreparation) {
                    clone_preparation_command(dir, program)
                } else {
                    hardened_host_command(dir, program)
                };
                command.args(args);
                command
            }
            Self::Sandboxed(sandbox) => sandbox
                .wrap(CommandSpec {
                    program: program.into(),
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                    cwd: Some(dir.into()),
                    extra_env: ENV
                        .into_iter()
                        .chain(ISOLATED_CONFIG_ENV)
                        .map(|(key, value)| (key.into(), value.into()))
                        .collect(),
                })
                .map_err(|error| GitError {
                    command: description.join(" "),
                    detail: format!("workspace measurement sandbox: {error}"),
                })?
                .to_owned_command(),
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        finish(description, output(&mut command))
    }

    pub(crate) fn run(self, dir: &Path, arguments: &[&str]) -> Result<Vec<u8>, GitError> {
        #[cfg(windows)]
        if let Self::Prepared(git) = self {
            return git.run(dir, arguments);
        }
        let args = [OPTIONS.as_slice(), arguments].concat();
        self.run_command(dir, "git", &args, arguments)
    }

    pub(crate) fn text(self, dir: &Path, arguments: &[&str]) -> Result<String, GitError> {
        String::from_utf8(self.run(dir, arguments)?)
            .map(|text| text.trim().to_owned())
            .map_err(|error| GitError {
                command: arguments.join(" "),
                detail: error.to_string(),
            })
    }

    /// Build the tree using a scratch index, including the original index's
    /// tracked files even if they are now ignored. Copy and remove the scratch
    /// index in the same boundary as Git: after replay, `.git` is untrusted.
    pub(crate) fn worktree_tree(self, dir: &Path) -> Result<String, GitError> {
        const SCRIPT: &str = r#"
set -e
GIT_INDEX_FILE="$PWD/.git/evorch-tree.index"
export GIT_INDEX_FILE
trap 'rm -f -- "$GIT_INDEX_FILE" || :' 0
if [ -d "$GIT_INDEX_FILE" ] || ! cp -- .git/index "$GIT_INDEX_FILE" 2>/dev/null; then
    git "$@" read-tree --empty
fi
git "$@" add --all -- :/
git "$@" write-tree
"#;
        let args = [&["-c", SCRIPT, "evorch-tree"], OPTIONS.as_slice()].concat();
        let tree = self.run_command(dir, "sh", &args, &["snapshot worktree tree"])?;
        Ok(String::from_utf8_lossy(&tree).trim().to_owned())
    }
}

#[cfg(not(windows))]
pub(crate) fn apply_to_clone(dir: &Path, input: &[u8]) -> Result<(), GitError> {
    let arguments = ["apply", "--binary", "--whitespace=nowarn", "-"];
    let mut command = clone_preparation_command(dir, "git");
    command.args(OPTIONS).args(arguments).stdin(Stdio::piped());
    let output = OwnedSession::spawn(&mut command).and_then(|session| session.output(Some(input)));
    finish(&arguments, output).map(drop)
}

/// Whether `commit` names a commit object `dir`'s repository holds. A missing
/// commit is `Ok(false)`; a repository that cannot be read is an error.
#[cfg(not(windows))]
pub(crate) fn commit_exists(dir: &Path, commit: &str) -> Result<bool, GitError> {
    let spec = format!("{commit}^{{commit}}");
    let arguments = ["rev-parse", "--verify", "--quiet", spec.as_str()];
    let mut command = hardened_host_command(dir, "git");
    command.args(OPTIONS).args(arguments);
    let output = output(&mut command).map_err(|error| GitError {
        command: arguments.join(" "),
        detail: error.to_string(),
    })?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) if output.stderr.is_empty() => Ok(false),
        _ => Err(GitError {
            command: arguments.join(" "),
            detail: format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }),
    }
}

#[cfg(not(windows))]
impl GitError {
    /// Whether git said the directory is no work tree: not a repository, or a
    /// bare one.
    pub(crate) fn is_not_a_work_tree(&self) -> bool {
        self.detail.contains("not a git repository")
            || self.detail.contains("must be run in a work tree")
    }
}

#[cfg(not(windows))]
pub(crate) fn text(dir: &Path, arguments: &[&str]) -> Result<String, GitError> {
    Execution::Host.text(dir, arguments)
}

/// A value from the user's own git config, which [`run`] deliberately ignores.
#[cfg(not(windows))]
pub(crate) fn user_config(dir: &Path, key: &str) -> Option<String> {
    let output = output(clean_command(dir, "git").args(["config", "--get", key])).ok()?;
    let value = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !value.is_empty()).then_some(value)
}
