//! What the pull request service needs from the rest of the harness: where a thread's
//! checkouts are, and which thread a run belongs to.

use sandbox::exec::environment::{key_eq, key_starts_with};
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
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_EXEC_PATH",
];

/// `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_COUNT` and the like change what `git` reads as configuration.
const GIT_CONFIG_PREFIX: &str = "GIT_CONFIG";

/// Variables whose value names a place: where a command is found (a list), the home and the
/// configuration directory. A relative or empty place means a different place from directory to
/// directory, so the core's question (asked from another directory) may not read what the shell
/// read. Every process has them, so for the shell only an override tells it apart from the core.
const PLACE_VARIABLES: &[(&str, bool)] = &[
    ("PATH", true),
    ("HOME", false),
    ("XDG_CONFIG_HOME", false),
    #[cfg(windows)]
    ("USERPROFILE", false),
    #[cfg(windows)]
    ("APPDATA", false),
    #[cfg(windows)]
    ("LOCALAPPDATA", false),
];

/// Whether `value` (a list of places when `list`) names only absolute places.
fn is_absolute_place(value: &str, list: bool) -> bool {
    if list {
        std::env::split_paths(value).all(|place| place.is_absolute())
    } else {
        std::path::Path::new(value).is_absolute()
    }
}

/// Whether an unsandboxed shell reads the same `gh` and `git` context as the core: none of
/// [`GH_CONTEXT_VARIABLES`] and no `GIT_CONFIG*` is set in the core's environment (`process`) or
/// in the variables the runtime adds to every shell (`shell_environment`), the places in `PATH`,
/// `HOME` and `XDG_CONFIG_HOME` of the core are all absolute, and the runtime overrides none of
/// these paths for the shell. On Windows this also covers the user profile and app data paths.
#[must_use]
pub fn gh_context_is_shared(
    shell_environment: &[(String, String)],
    process: &[(String, String)],
) -> bool {
    let picks_the_context = process.iter().chain(shell_environment).any(|(name, _)| {
        GH_CONTEXT_VARIABLES.iter().any(|key| key_eq(name, key))
            || key_starts_with(name.as_ref(), GIT_CONFIG_PREFIX)
    });
    let overridden = shell_environment
        .iter()
        .any(|(name, _)| PLACE_VARIABLES.iter().any(|(place, _)| key_eq(name, place)));
    let relative = process.iter().any(|(name, value)| {
        PLACE_VARIABLES
            .iter()
            .any(|(place, list)| key_eq(name, place) && !is_absolute_place(value, *list))
    });
    !picks_the_context && !overridden && !relative
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(name: &str) -> (String, String) {
        (name.to_owned(), "value".to_owned())
    }

    fn set(name: &str, value: &str) -> Vec<(String, String)> {
        vec![(name.to_owned(), value.to_owned())]
    }

    // Given: no variable of the shell's or the core's own environment that picks an account, a
    //        host, a configuration or a repository, and absolute places in the usual variables
    // When: the contexts are compared
    // Then: they are the same
    #[test]
    fn a_plain_environment_shares_the_context() {
        #[cfg(windows)]
        let process = [
            ("Home".to_owned(), r"C:\Users\me".to_owned()),
            (
                "Path".to_owned(),
                r"C:\Program Files\Git\cmd;D:\bin".to_owned(),
            ),
            (
                "AppData".to_owned(),
                r"C:\Users\me\AppData\Roaming".to_owned(),
            ),
        ];
        #[cfg(not(windows))]
        let process = [
            ("HOME".to_owned(), "/home/me".to_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("XDG_CONFIG_HOME".to_owned(), "/home/me/.config".to_owned()),
        ];
        assert!(gh_context_is_shared(&[pair("RUST_LOG")], &process));
        assert!(gh_context_is_shared(&[], &[]));
    }

    // Given: a variable that changes which account, host, configuration, search path, home or
    //        repository `gh` or `git` use, set for the shell or in the core's own environment
    // When: the contexts are compared
    // Then: they are not the same
    #[test]
    fn a_variable_that_changes_the_account_or_the_repository_breaks_it() {
        for name in GH_CONTEXT_VARIABLES
            .iter()
            .chain(&["GIT_CONFIG_GLOBAL", "GIT_CONFIG_COUNT"])
        {
            assert!(!gh_context_is_shared(&[pair(name)], &[]), "{name} added");
            assert!(
                !gh_context_is_shared(&[], &set(name, "/x")),
                "{name} inherited"
            );
        }
        for (name, _) in PLACE_VARIABLES {
            assert!(
                !gh_context_is_shared(&[pair(name)], &[]),
                "{name} overridden"
            );
        }
    }

    // Given: a search path, home or configuration directory of the core that is relative, or a
    //        search path with an empty element (the current directory)
    // When: the contexts are compared
    // Then: they are not the same, since the shell and the core's question run in different
    //       directories
    #[test]
    fn a_relative_or_empty_place_breaks_it() {
        for (name, value) in [
            ("PATH", "/usr/bin::/bin"),
            ("PATH", "/usr/bin:bin"),
            ("PATH", ""),
            ("PATH", ":/usr/bin"),
            ("HOME", "home"),
            ("HOME", ""),
            ("XDG_CONFIG_HOME", "."),
        ] {
            assert!(
                !gh_context_is_shared(&[], &set(name, value)),
                "{name}={value:?}"
            );
        }
    }
}
