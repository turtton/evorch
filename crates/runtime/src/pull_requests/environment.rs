//! What the pull request service needs from the rest of the harness: where a thread's
//! checkouts are, and which thread a run belongs to.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::checkout::{CheckoutResolution, resolve_blocking, resolve_call_blocking};

/// Facts about threads the service reads from the runtime.
pub trait ThreadEnvironment: Send + Sync {
    /// The thread a run belongs to, if it is known. May read the database.
    fn thread_of_run(&self, run_id: &str) -> Option<String>;

    /// The directories a thread's work can be in: the project it is bound to, the allowed
    /// directories and the read-only directories declared for it. Never the project the
    /// window happens to have selected.
    fn checkout_directories(&self, thread_id: &str) -> Vec<PathBuf>;

    /// Finds the checkout of `head_branch` of `head_repository` among `directories`: the only
    /// place the service runs `git`. The default reads the repositories; a test replaces it to
    /// see whether it was asked.
    fn resolve_checkout(
        &self,
        directories: &[PathBuf],
        head_repository: Option<&str>,
        head_branch: &str,
        budget: Duration,
    ) -> CheckoutResolution {
        resolve_blocking(
            directories,
            head_repository,
            head_branch,
            budget,
            self.spawn_ledger(),
        )
    }

    /// The checkout the shell call ran in ([`resolve_call_blocking`]): the only place a link made
    /// from a `gh pr create` runs `git`. The default reads the repositories; a test replaces it to
    /// see whether it was asked.
    fn resolve_call_checkout(
        &self,
        directories: &[PathBuf],
        call_dir: &Path,
        head_repository: Option<&str>,
        head_branch: &str,
        budget: Duration,
    ) -> CheckoutResolution {
        resolve_call_blocking(
            directories,
            call_dir,
            head_repository,
            head_branch,
            budget,
            self.spawn_ledger(),
        )
    }

    /// Whether a shell that runs without the sandbox reads the same `gh` account, host and
    /// `git` repository as the core's own questions do. `false` (the default) when it cannot be
    /// said: a variable that picks a token, a host, a configuration directory, `HOME`, `PATH` or
    /// a repository is set for that shell, or may differ from the core's.
    fn shell_shares_gh_auth(&self) -> bool {
        false
    }

    /// The core's ledger, when this environment is the core's: the `git` of
    /// [`resolve_checkout`](Self::resolve_checkout) is registered in it and
    /// does not start once its spawn fence is closed.
    fn spawn_ledger(&self) -> Option<sandbox::SpawnLedger> {
        None
    }
}

/// Variables that decide which GitHub account, host, repository or configuration a `gh` run
/// uses, or which repository a `git` run reads. When one is set anywhere the shell can read it,
/// the shell's `gh pr create` and the core's own question may not agree, so nothing is linked on
/// the strength of one answering the other. The core's own question removes some of them
/// (`ENV_REMOVE`) and runs in another directory, which is why even a plain value counts.
const GH_CONTEXT_VARIABLES: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GH_CONFIG_DIR",
    "GH_HOST",
    "GH_REPO",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_CEILING_DIRECTORIES",
];

/// Variables every process has, so only an override for the shell tells it apart from the core.
const SHELL_OVERRIDE_VARIABLES: &[&str] = &["PATH", "HOME", "XDG_CONFIG_HOME"];

/// Whether an unsandboxed shell reads the same `gh` and `git` context as the core: none of
/// [`GH_CONTEXT_VARIABLES`] is set in the core's environment (`in_process`) or in the variables
/// the runtime adds to every shell (`shell_environment`), and the runtime overrides none of
/// `PATH`, `HOME` and `XDG_CONFIG_HOME` for the shell.
#[must_use]
pub fn gh_context_is_shared(
    shell_environment: &[(String, String)],
    in_process: &dyn Fn(&str) -> bool,
) -> bool {
    let added = |name: &str| shell_environment.iter().any(|(added, _)| added == name);
    !GH_CONTEXT_VARIABLES
        .iter()
        .any(|name| in_process(name) || added(name))
        && !SHELL_OVERRIDE_VARIABLES.iter().any(|name| added(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(name: &str) -> (String, String) {
        (name.to_owned(), "value".to_owned())
    }

    // Given: no variable of the shell's or the core's own environment that picks an account, a
    //        host, a configuration or a repository
    // When: the contexts are compared
    // Then: they are the same
    #[test]
    fn a_plain_environment_shares_the_context() {
        assert!(gh_context_is_shared(&[pair("RUST_LOG")], &|name| name == "HOME"));
        assert!(gh_context_is_shared(&[], &|_| false));
    }

    // Given: a variable that changes which account, host, configuration, search path, home or
    //        repository `gh` or `git` use, set for the shell or in the core's own environment
    // When: the contexts are compared
    // Then: they are not the same
    #[test]
    fn a_variable_that_changes_the_account_or_the_repository_breaks_it() {
        for name in GH_CONTEXT_VARIABLES {
            assert!(
                !gh_context_is_shared(&[pair(name)], &|_| false),
                "{name} added"
            );
            assert!(
                !gh_context_is_shared(&[], &|set| set == *name),
                "{name} inherited"
            );
        }
        for name in SHELL_OVERRIDE_VARIABLES {
            assert!(
                !gh_context_is_shared(&[pair(name)], &|_| false),
                "{name} overridden"
            );
        }
    }
}
