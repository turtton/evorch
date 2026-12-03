//! The only external write port for the issue submission service. Specs carry
//! only participant-reviewed bytes (or the closed-fact auto rendering) and the
//! trusted destination. Neither the command's text nor its raw output is logged.
use std::{io, path::PathBuf, process::Stdio, time::Duration};

use sandbox::{
    SpawnLedger,
    ledger::ChildKind,
    owned::{OwnedChild, OwnedCommand},
};
use storage::issue_submissions::{Finish, NotSentReason};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::Instant,
};

pub(super) const SEND_SAFETY_LIMIT: Duration = Duration::from_secs(5 * 60);
const MAX_STDOUT: u64 = 2048;
const ENV_REMOVE: &[&str] = &[
    "GH_HOST",
    "GH_REPO",
    "GH_DEBUG",
    "DEBUG",
    "GH_FORCE_TTY",
    "GH_BROWSER",
    "GH_EDITOR",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GH_ACCESSIBLE_COLORS",
    "GH_ACCESSIBLE_PROMPTER",
    "GH_COLOR_LABELS",
    "CLICOLOR_FORCE",
    "GIT_TRACE",
    "GIT_TRACE2",
    "GIT_TRACE2_EVENT",
    "GIT_TRACE2_PERF",
    "GIT_TRACE_CURL",
    "GIT_CURL_VERBOSE",
];
const ENV_SET: &[(&str, &str)] = &[
    ("GH_PROMPT_DISABLED", "1"),
    ("GH_PAGER", "cat"),
    ("PAGER", "cat"),
    ("NO_COLOR", "1"),
    ("CLICOLOR", "0"),
    ("GH_NO_UPDATE_NOTIFIER", "1"),
    ("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1"),
    ("GH_SPINNER_DISABLED", "1"),
    ("TERM", "dumb"),
];

pub(super) struct Spec {
    pub args: Vec<String>,
    pub input: Option<String>,
    pub env_remove: &'static [&'static str],
    pub env_set: &'static [(&'static str, &'static str)],
}

impl Spec {
    fn new(args: &[&str], input: Option<String>) -> Self {
        Self {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            input,
            env_remove: ENV_REMOVE,
            env_set: ENV_SET,
        }
    }
}

pub(super) enum ProcessResult {
    Completed(Vec<u8>),
    NotFound,
    NotStarted,
    Unconfirmed,
}

#[async_trait::async_trait]
pub(super) trait Runner: Send + Sync {
    async fn run(
        &self,
        spec: Spec,
        deadline: Instant,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> ProcessResult;
}

pub(super) struct OwnedRunner {
    pub ledger: SpawnLedger,
    pub cwd: PathBuf,
}

#[async_trait::async_trait]
impl Runner for OwnedRunner {
    async fn run(
        &self,
        spec: Spec,
        deadline: Instant,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) -> ProcessResult {
        if *stop.borrow() || Instant::now() >= deadline {
            return ProcessResult::NotStarted;
        }
        let mut command = OwnedCommand::new("gh");
        command
            .args(&spec.args)
            .current_dir(&self.cwd)
            .stdin(if spec.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for key in spec.env_remove {
            command.env_remove(key);
        }
        for (key, value) in spec.env_set {
            command.env(key, value);
        }
        #[cfg(target_os = "linux")]
        let launched = OwnedChild::spawn_blocking_until(
            self.ledger.clone(),
            ChildKind::IssueSubmission,
            command,
            stop.clone(),
            deadline,
        )
        .await;
        #[cfg(not(target_os = "linux"))]
        let launched = OwnedChild::spawn_blocking(
            Some(self.ledger.clone()),
            ChildKind::IssueSubmission,
            None,
            command,
        )
        .await;
        let mut child = match launched {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return ProcessResult::NotFound;
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return ProcessResult::NotStarted;
            }
            // Failure collecting ExecOk does not always prove that exec was not reached.
            Err(_) => return ProcessResult::Unconfirmed,
        };
        let stdin = child.take_stdin();
        let Some(stdout) = child.take_stdout() else {
            reap(child).await;
            return ProcessResult::Unconfirmed;
        };
        // The normal end is the owned child's wait. The cap and deadline are
        // independent safety brakes for a child that never closes its pipes.
        let exchange = async {
            let write = async {
                if let Some(body) = spec.input {
                    stdin
                        .ok_or(io::ErrorKind::BrokenPipe)?
                        .write_all(body.as_bytes())
                        .await?;
                }
                Ok::<_, io::Error>(())
            };
            let read = async {
                let mut bytes = Vec::new();
                stdout.take(MAX_STDOUT + 1).read_to_end(&mut bytes).await?;
                if bytes.len() as u64 > MAX_STDOUT {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(bytes)
            };
            let (_, bytes, status) = tokio::try_join!(write, read, child.wait())?;
            Ok::<_, io::Error>((bytes, status.success()))
        };
        let result = before_safety_limit(exchange, deadline, &mut stop)
            .await
            .and_then(Result::ok);
        match result {
            Some((bytes, true)) => ProcessResult::Completed(bytes),
            Some((_, false)) => ProcessResult::Unconfirmed,
            None => {
                reap(child).await;
                ProcessResult::Unconfirmed
            }
        }
    }
}

async fn reap(mut child: OwnedChild) {
    let _ = tokio::task::spawn_blocking(move || child.kill_and_reap_blocking()).await;
}

async fn before_safety_limit<T>(
    work: impl Future<Output = T>,
    deadline: Instant,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Option<T> {
    tokio::select! {
        result = work => Some(result),
        _ = stop.wait_for(|stopped| *stopped) => None,
        _ = tokio::time::sleep_until(deadline) => None,
    }
}

pub(super) async fn auth(
    runner: &dyn Runner,
    deadline: Instant,
    stop: tokio::sync::watch::Receiver<bool>,
) -> Result<(), NotSentReason> {
    match runner
        .run(
            Spec::new(
                &["auth", "status", "--active", "--hostname", "github.com"],
                None,
            ),
            deadline,
            stop,
        )
        .await
    {
        ProcessResult::Completed(_) => Ok(()),
        ProcessResult::NotFound => Err(NotSentReason::MissingGh),
        _ => Err(NotSentReason::AuthFailed),
    }
}

pub(super) async fn create(
    runner: &dyn Runner,
    repo: &str,
    title: &str,
    body: String,
    deadline: Instant,
    stop: tokio::sync::watch::Receiver<bool>,
) -> Finish {
    let repo_arg = format!("github.com/{repo}");
    let spec = Spec::new(
        &[
            "issue",
            "create",
            "--repo",
            &repo_arg,
            "--title",
            title,
            "--body-file",
            "-",
        ],
        Some(body),
    );
    match runner.run(spec, deadline, stop).await {
        ProcessResult::Completed(output) => receipt(repo, &output).unwrap_or(Finish::Unknown),
        ProcessResult::NotFound => Finish::NotSent(NotSentReason::MissingGh),
        ProcessResult::NotStarted => Finish::NotSent(NotSentReason::CreateNotStarted),
        ProcessResult::Unconfirmed => Finish::Unknown,
    }
}

fn receipt(repo: &str, stdout: &[u8]) -> Option<Finish> {
    let line = std::str::from_utf8(stdout).ok()?;
    let line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line);
    let path = line.strip_prefix("https://github.com/")?;
    let (output_repo, number) = path.rsplit_once("/issues/")?;
    if !output_repo.eq_ignore_ascii_case(repo)
        || number.starts_with('0')
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(Finish::Sent {
        issue_number: number.parse().ok()?,
        issue_url: line.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn issue_submission_safety_limit_is_not_a_normal_completion_signal() {
        let (_keep_stop_open, mut stop) = tokio::sync::watch::channel(false);
        let deadline = Instant::now() + SEND_SAFETY_LIMIT;
        assert_eq!(
            before_safety_limit(std::future::ready(7), deadline, &mut stop).await,
            Some(7)
        );
        let (entered, ready) = tokio::sync::oneshot::channel();
        let stalled = tokio::spawn(async move {
            before_safety_limit(
                async {
                    let _ = entered.send(());
                    std::future::pending::<u32>().await
                },
                deadline,
                &mut stop,
            )
            .await
        });
        ready.await.unwrap();
        tokio::time::advance(SEND_SAFETY_LIMIT).await;
        assert_eq!(stalled.await.unwrap(), None);
    }

    #[test]
    fn issue_submission_only_accepts_the_exact_github_issue_url() {
        for bad in [
            "http://github.com/a/b/issues/1",
            "https://example.com/a/b/issues/1",
            "https://github.com/a/c/issues/1",
            "https://github.com/a/b/issues/0",
            "https://github.com/a/b/issues/01",
            "https://github.com/a/b/issues/+1",
            "https://github.com/a/b/issues/1?x=y",
            "https://github.com/a/b/issues/1\nextra",
            "https://github.com/a/b/pull/1",
        ] {
            assert!(receipt("a/b", bad.as_bytes()).is_none(), "{bad}");
        }
        assert!(matches!(
            receipt("a/b", b"https://github.com/a/b/issues/7\n"),
            Some(Finish::Sent {
                issue_number: 7,
                ..
            })
        ));
    }
}
