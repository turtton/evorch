//! The `gh` client of the GitHub intake: one pool of permits over the pull request monitor's
//! process runner, environment and failure classes.
//!
//! Whoever composes the host creates one client and passes clones of it around, so that all
//! of them share the permits.

use std::sync::Arc;
use std::time::Duration;

use runtime::pull_requests::source::{classify_failure, gh_process_spec};
use runtime::pull_requests::{FetchError, ProcessError, ProcessOutput, ProcessRunner, ReapedRun};
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) const GH_MAX_CONCURRENT: usize = 3;
/// How long a tool call waits for one of the permits.
pub(crate) const TOOL_PERMIT_WAIT: Duration = Duration::from_secs(10);
pub(crate) const READ_DEADLINE: Duration = Duration::from_secs(30);
pub(crate) const READ_STDOUT_LIMIT: usize = 2 * 1024 * 1024;
pub(crate) const POLL_DEADLINE: Duration = Duration::from_secs(30);
pub(crate) const POLL_STDOUT_LIMIT: usize = 256 * 1024;
pub(crate) const VIEWER_DEADLINE: Duration = Duration::from_secs(15);
pub(crate) const VIEWER_STDOUT_LIMIT: usize = 16 * 1024;
/// The lookup and the POST of a comment.
pub(crate) const COMMENT_DEADLINE: Duration = Duration::from_secs(30);
pub(crate) const COMMENT_STDOUT_LIMIT: usize = 16 * 1024;

#[derive(Clone)]
pub(crate) struct GhClient {
    runner: Arc<dyn ProcessRunner>,
    program: String,
    permits: Arc<Semaphore>,
}

impl GhClient {
    pub(crate) fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        Self {
            runner,
            program: "gh".into(),
            permits: Arc::new(Semaphore::new(GH_MAX_CONCURRENT)),
        }
    }

    /// `None` when no permit came free within [`TOOL_PERMIT_WAIT`].
    pub(crate) async fn tool_permit(&self) -> Option<OwnedSemaphorePermit> {
        tokio::time::timeout(TOOL_PERMIT_WAIT, self.permits.clone().acquire_owned())
            .await
            .ok()?
            .ok()
    }

    /// A permit for polling, waited for without a limit: whoever polls gives up by dropping
    /// the wait.
    pub(crate) async fn poll_permit(&self) -> Option<OwnedSemaphorePermit> {
        self.permits.clone().acquire_owned().await.ok()
    }

    #[cfg(test)]
    pub(crate) fn free_permits(&self) -> usize {
        self.permits.available_permits()
    }

    /// One `gh api graphql` call. The permit is taken and released before this returns,
    /// whatever the outcome.
    ///
    /// A deadline drops the runner's future; ending and reaping the child is left to the
    /// runner's process guard, which may still be at work when this returns.
    pub(crate) async fn graphql(
        &self,
        permit: OwnedSemaphorePermit,
        query: &str,
        strings: &[(&str, &str)],
        ints: &[(&str, u64)],
        deadline: Duration,
        stdout_limit: usize,
    ) -> Result<Vec<u8>, FetchError> {
        let _permit = permit;
        let spec = gh_process_spec(
            &self.program,
            graphql_arguments(query, strings, ints),
            stdout_limit,
        );
        let output = match tokio::time::timeout(deadline, self.runner.run(spec)).await {
            Err(_elapsed) => return Err(FetchError::Timeout(deadline)),
            Ok(Err(ProcessError::NotFound)) => return Err(FetchError::GhNotFound),
            Ok(Err(_)) => return Err(FetchError::Other("gh could not be run".into())),
            Ok(Ok(output)) => output,
        };
        // The runner ends a process whose output passes the limit, so this comes before the
        // exit code is read.
        if output.stdout_truncated {
            return Err(FetchError::InvalidResponse(
                "output over the size limit".into(),
            ));
        }
        if output.exit_code == Some(0) {
            return Ok(output.stdout);
        }
        Err(tokio::task::spawn_blocking(move || failure_of(&output))
            .await
            .unwrap_or_else(|_| FetchError::Other("gh failed".into())))
    }
}

impl GhClient {
    /// One `gh api graphql` mutation, answered only once its child is confirmed ended or is
    /// known not to be (see [`ProcessRunner::run_reaped`]). The permit is released then and no
    /// earlier. The future must be awaited to its end.
    pub(crate) async fn mutate(
        &self,
        permit: OwnedSemaphorePermit,
        query: &str,
        strings: &[(&str, &str)],
        deadline: Duration,
        stdout_limit: usize,
    ) -> ReapedRun {
        let _permit = permit;
        let spec = gh_process_spec(
            &self.program,
            graphql_arguments(query, strings, &[]),
            stdout_limit,
        );
        self.runner.run_reaped(spec, deadline).await
    }
}

/// What a nonzero exit means. A complete GraphQL answer that carries errors is an unusable
/// answer whatever stderr says; nothing else of its stdout is ever used.
fn failure_of(output: &ProcessOutput) -> FetchError {
    if serde_json::from_slice::<Value>(&output.stdout).is_ok_and(|answer| carries_errors(&answer)) {
        return FetchError::InvalidResponse("GraphQL errors".into());
    }
    classify_failure(output)
}

/// Whether a GraphQL answer has a top-level `errors` that is anything but absent or `[]`.
pub(crate) fn carries_errors(answer: &Value) -> bool {
    answer
        .get("errors")
        .is_some_and(|errors| !errors.as_array().is_some_and(Vec::is_empty))
}

/// The argument vector of `gh api graphql`. Every string variable goes through `-f`, which
/// passes raw text: `-F` would type it and read a leading `@` as a file.
pub(crate) fn graphql_arguments(
    query: &str,
    strings: &[(&str, &str)],
    ints: &[(&str, u64)],
) -> Vec<String> {
    let mut arguments: Vec<String> = ["api", "graphql", "--hostname", "github.com", "-f"]
        .map(str::to_owned)
        .into();
    arguments.push(format!("query={query}"));
    for (name, value) in strings {
        arguments.push("-f".into());
        arguments.push(format!("{name}={value}"));
    }
    for (name, value) in ints {
        arguments.push("-F".into());
        arguments.push(format!("{name}={value}"));
    }
    arguments
}

/// What a failed call is told as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GhFailure {
    Unavailable,
    GhUnavailable,
    RateLimited,
}

pub(crate) fn gh_failure(error: &FetchError) -> GhFailure {
    match error {
        FetchError::RateLimited(_) => GhFailure::RateLimited,
        FetchError::GhNotFound
        | FetchError::Unauthenticated(_)
        | FetchError::Network(_)
        | FetchError::Timeout(_) => GhFailure::GhUnavailable,
        _ => GhFailure::Unavailable,
    }
}
