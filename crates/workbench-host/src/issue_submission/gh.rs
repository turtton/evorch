//! The only external write port for the issue submission service. Specs carry
//! only participant-reviewed bytes (or the closed-fact auto rendering) and the
//! trusted destination. Neither the command's text nor its raw output is logged.
use std::{io, time::Duration};
#[cfg(not(windows))]
use std::{path::PathBuf, process::Stdio};

use sandbox::SpawnLedger;
#[cfg(windows)]
use sandbox::windows::Child as OwnedChild;
#[cfg(not(windows))]
use sandbox::{
    ledger::ChildKind,
    owned::{OwnedChild, OwnedCommand},
};
use storage::issue_submissions::{Finish, NotSentReason};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::Instant,
};
use workbench_protocol::namespaces::improvement::submission::{GhState, validate_account};

pub(super) const SEND_SAFETY_LIMIT: Duration = Duration::from_secs(5 * 60);
const MAX_STDOUT: u64 = 2048;
const MAX_STDERR: u64 = 2048;
#[cfg(any(test, not(windows)))]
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
#[cfg(any(test, not(windows)))]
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
    /// Keep the first bytes of stderr for a command that exits with a failure. Only a fixed
    /// phrase is looked for in it; it is never logged or shown.
    pub capture_stderr: bool,
    #[cfg(any(test, not(windows)))]
    pub env_remove: &'static [&'static str],
    #[cfg(any(test, not(windows)))]
    pub env_set: &'static [(&'static str, &'static str)],
}

impl Spec {
    fn new(args: &[&str], input: Option<String>) -> Self {
        Self {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            input,
            capture_stderr: false,
            #[cfg(any(test, not(windows)))]
            env_remove: ENV_REMOVE,
            #[cfg(any(test, not(windows)))]
            env_set: ENV_SET,
        }
    }

    fn capturing(args: &[&str]) -> Self {
        Self {
            capture_stderr: true,
            ..Self::new(args, None)
        }
    }
}

pub(super) enum ProcessResult {
    Completed(Vec<u8>),
    /// Exited with a failure status. Carries stderr when the spec asked for it.
    Failed(Vec<u8>),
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
    #[cfg(not(windows))]
    pub cwd: PathBuf,
}

impl OwnedRunner {
    #[cfg(windows)]
    async fn launch(
        &self,
        spec: &Spec,
        deadline: Instant,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<OwnedChild> {
        let request = windows_security::job::IssueCommand::new(&spec.args, spec.input.is_some())?;
        sandbox::windows::issue_cli(self.ledger.clone(), request, stop, deadline).await
    }

    #[cfg(not(windows))]
    async fn launch(
        &self,
        spec: &Spec,
        deadline: Instant,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<OwnedChild> {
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
            .stderr(if spec.capture_stderr {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        for key in spec.env_remove {
            command.env_remove(key);
        }
        for (key, value) in spec.env_set {
            command.env(key, value);
        }
        #[cfg(target_os = "linux")]
        {
            OwnedChild::spawn_blocking_until(
                self.ledger.clone(),
                ChildKind::IssueSubmission,
                command,
                stop,
                deadline,
            )
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (stop, deadline);
            OwnedChild::spawn_blocking(
                Some(self.ledger.clone()),
                ChildKind::IssueSubmission,
                None,
                command,
            )
            .await
        }
    }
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
        let launched = self.launch(&spec, deadline, stop.clone()).await;
        let mut child = match launched {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return ProcessResult::NotFound;
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return ProcessResult::NotStarted;
            }
            // The Windows owner wraps every error at or beyond ResumeThread
            // as Other. Only a pre-resume cancellation can reach this arm.
            #[cfg(windows)]
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
                ) =>
            {
                return ProcessResult::NotStarted;
            }
            // Failure collecting ExecOk does not always prove that exec was not reached.
            Err(_) => return ProcessResult::Unconfirmed,
        };
        let stdin = child.take_stdin();
        let stderr = child.take_stderr();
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
            let read = read_output(stdout);
            // The first bytes only; the rest is drained so the child never blocks on a full pipe.
            let read_err = async {
                let mut bytes = Vec::new();
                if let Some(stderr) = stderr {
                    let limit = if spec.capture_stderr { MAX_STDERR } else { 0 };
                    let mut limited = stderr.take(limit);
                    limited.read_to_end(&mut bytes).await?;
                    tokio::io::copy(&mut limited.into_inner(), &mut tokio::io::sink()).await?;
                }
                Ok::<_, io::Error>(bytes)
            };
            let (_, bytes, err, status) = tokio::try_join!(write, read, read_err, child.wait())?;
            Ok::<_, io::Error>((bytes, err, status.success()))
        };
        let result = before_safety_limit(exchange, deadline, &mut stop)
            .await
            .and_then(Result::ok);
        match result {
            Some((bytes, _, true)) => ProcessResult::Completed(bytes),
            Some((_, err, false)) => ProcessResult::Failed(err),
            None => {
                reap(child).await;
                ProcessResult::Unconfirmed
            }
        }
    }
}

async fn read_output(stdout: impl tokio::io::AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stdout.take(MAX_STDOUT + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > MAX_STDOUT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

async fn reap(mut child: OwnedChild) {
    #[cfg(windows)]
    let _ = child.kill_and_wait().await;
    #[cfg(not(windows))]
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

/// The oldest `gh` whose `auth status` has `--active` (measured: 2.55.0 answers "unknown flag:
/// --active", 2.56.0 too, 2.57.0 accepts it). Older versions cannot be asked reliably.
const MIN_ACTIVE: (u32, u32, u32) = (2, 57, 0);
/// The oldest `gh` whose `auth status` has `--json` (measured: 2.80.0 answers "unknown flag:
/// --json", 2.81.0 accepts it).
const MIN_JSON: (u32, u32, u32) = (2, 81, 0);
/// What `gh auth status` (text form) prints on stderr, with exit status 1, when no account is
/// signed in. The same text was measured on 2.40.0 to 2.106.0.
const SIGNED_OUT_PHRASE: &[u8] = b"You are not logged into any GitHub hosts";

fn parse_version(stdout: &[u8]) -> Option<(u32, u32, u32)> {
    let text = std::str::from_utf8(stdout).ok()?;
    let version = text.lines().next()?.strip_prefix("gh version ")?;
    let version = version.split_whitespace().next()?;
    let mut parts = version.split('.').map(|part| {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    });
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// A login only when it is one `gh` could have printed: anything else is "no name".
fn account(text: &str) -> Option<String> {
    validate_account(text).ok().map(|()| text.to_owned())
}

fn signed_in(login: Option<&str>) -> GhState {
    GhState::SignedIn {
        account: login.and_then(account),
    }
}

/// `auth status --active --hostname github.com --json hosts`, which exits 0 whatever the
/// sign-in (measured on 2.81.0, 2.83.2, 2.97.0, 2.106.0): signed out is `{"hosts":{}}`, a
/// working login is `state: "success"`, a token `gh` could not check is `state: "error"`.
fn json_state(stdout: &[u8]) -> GhState {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return GhState::Unconfirmed;
    };
    let Some(hosts) = value.get("hosts").and_then(serde_json::Value::as_object) else {
        return GhState::Unconfirmed;
    };
    let Some(entries) = hosts.get("github.com") else {
        return GhState::SignedOut;
    };
    let Some(entry) = entries.as_array().map(|entries| entries.first()) else {
        return GhState::Unconfirmed;
    };
    let Some(entry) = entry else {
        return GhState::SignedOut;
    };
    match entry.get("state").and_then(serde_json::Value::as_str) {
        Some("success") => signed_in(entry.get("login").and_then(serde_json::Value::as_str)),
        Some("refresh_expired") => GhState::SignedOut,
        _ => GhState::Unconfirmed,
    }
}

/// The text form, for a `gh` older than [`MIN_JSON`]: exit 0 prints
/// `  ✓ Logged in to github.com account <login> (<source>)` (measured on 2.57.0, 2.58.0, 2.59.0, 2.60.0, 2.80.0 and
/// 2.106.0), exit 1 with [`SIGNED_OUT_PHRASE`] on stderr means nobody is signed in, and any
/// other failure (a token that could not be checked) is not a statement about the login.
fn text_state(result: ProcessResult) -> GhState {
    match result {
        ProcessResult::Completed(stdout) => {
            const MARK: &str = "Logged in to github.com account ";
            let login = std::str::from_utf8(&stdout).ok().and_then(|text| {
                let rest = &text[text.find(MARK)? + MARK.len()..];
                rest.split_whitespace().next()
            });
            signed_in(login)
        }
        ProcessResult::Failed(stderr)
            if stderr
                .windows(SIGNED_OUT_PHRASE.len())
                .any(|window| window == SIGNED_OUT_PHRASE) =>
        {
            GhState::SignedOut
        }
        ProcessResult::NotFound => GhState::Missing,
        _ => GhState::Unconfirmed,
    }
}

/// Where `gh` stands: absent, too old, signed out, signed in (as whom), or not confirmed.
///
/// The exit status cannot tell an old `gh` from a signed-out one (an unknown flag and "not
/// logged in" both exit 1), so the version decides which question to ask. Only a missing
/// executable, a version that cannot be read, or a failure of the question itself is
/// `Unconfirmed`. Nothing `gh` prints is logged.
pub(super) async fn status(
    runner: &dyn Runner,
    deadline: Instant,
    stop: tokio::sync::watch::Receiver<bool>,
) -> GhState {
    let version = match runner
        .run(Spec::new(&["--version"], None), deadline, stop.clone())
        .await
    {
        ProcessResult::Completed(stdout) => parse_version(&stdout),
        ProcessResult::NotFound => return GhState::Missing,
        _ => None,
    };
    let Some(version) = version else {
        return GhState::Unconfirmed;
    };
    if version < MIN_ACTIVE {
        return GhState::Outdated;
    }
    if version >= MIN_JSON {
        let spec = Spec::new(
            &[
                "auth",
                "status",
                "--active",
                "--hostname",
                "github.com",
                "--json",
                "hosts",
            ],
            None,
        );
        return match runner.run(spec, deadline, stop).await {
            ProcessResult::Completed(stdout) => json_state(&stdout),
            ProcessResult::NotFound => GhState::Missing,
            _ => GhState::Unconfirmed,
        };
    }
    let spec = Spec::capturing(&["auth", "status", "--active", "--hostname", "github.com"]);
    text_state(runner.run(spec, deadline, stop).await)
}

/// Check the same verified installation used by the Windows owner.
#[cfg(windows)]
pub(super) fn gh_on_path() -> bool {
    windows_security::job::IssueCommand::available()
}

/// Whether an executable gh is on PATH. Nothing is started.
#[cfg(not(windows))]
pub(super) fn gh_on_path() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join("gh");
        candidate.metadata().is_ok_and(|meta| {
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = true;
            meta.is_file() && executable
        })
    })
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
    creation_result(repo, runner.run(spec, deadline, stop).await)
}

fn creation_result(repo: &str, result: ProcessResult) -> Finish {
    match result {
        ProcessResult::Completed(output) => receipt(repo, &output).unwrap_or(Finish::Unknown),
        ProcessResult::NotFound => Finish::NotSent(NotSentReason::MissingGh),
        ProcessResult::NotStarted => Finish::NotSent(NotSentReason::CreateNotStarted),
        ProcessResult::Unconfirmed | ProcessResult::Failed(_) => Finish::Unknown,
    }
}

fn receipt(repo: &str, stdout: &[u8]) -> Option<Finish> {
    let line = std::str::from_utf8(stdout).ok()?;
    let line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line);
    let receipt = storage::issue_submissions::issue_receipt(repo, line)?;
    Some(Finish::Sent {
        issue_number: receipt.issue_number,
        issue_url: receipt.issue_url,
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

    /// Plays back what a `gh` of a given version printed (see the measurements in `status`).
    struct Script {
        results: std::sync::Mutex<std::collections::VecDeque<ProcessResult>>,
        asked: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl Script {
        fn new(results: Vec<ProcessResult>) -> Self {
            Self {
                results: std::sync::Mutex::new(results.into()),
                asked: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl Runner for Script {
        async fn run(
            &self,
            spec: Spec,
            _: Instant,
            _: tokio::sync::watch::Receiver<bool>,
        ) -> ProcessResult {
            self.asked.lock().unwrap().push(spec.args);
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .expect("an unexpected gh process")
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_closed_fence_reports_create_not_started_before_looking_up_gh() {
        let runner = OwnedRunner {
            ledger: SpawnLedger::new(),
        };
        runner.ledger.close_fence();
        let (_keep, stop) = tokio::sync::watch::channel(false);
        // Even a fence regression must never submit an issue or query a live account.
        let result = runner
            .run(
                Spec::new(&["--version"], None),
                Instant::now() + SEND_SAFETY_LIMIT,
                stop,
            )
            .await;
        let finish = creation_result("owner/repo", result);
        assert!(matches!(
            finish,
            Finish::NotSent(NotSentReason::CreateNotStarted)
        ));
        assert_eq!(runner.ledger.child_stats().registered, 0);
        assert!(runner.ledger.workers().is_empty());
    }

    #[tokio::test]
    async fn oversized_or_uncertain_issue_results_never_trigger_a_second_send() {
        let exact = vec![b'x'; MAX_STDOUT as usize];
        assert_eq!(read_output(&exact[..]).await.unwrap(), exact);
        let overflow = read_output(tokio::io::repeat(b'x')).await.unwrap_err();
        assert_eq!(overflow.kind(), io::ErrorKind::InvalidData);
        for outcome in [
            ProcessResult::Unconfirmed,
            ProcessResult::Failed(Vec::new()),
            done("https://github.com/different/repo/issues/1\r\n"),
        ] {
            let script = Script::new(vec![outcome]);
            let (_keep, stop) = tokio::sync::watch::channel(false);
            let finish = create(
                &script,
                "owner/repo",
                "title",
                "reviewed body".into(),
                Instant::now() + SEND_SAFETY_LIMIT,
                stop,
            )
            .await;
            assert!(matches!(finish, Finish::Unknown));
            assert_eq!(script.asked.lock().unwrap().len(), 1);
        }
    }

    fn version(text: &str) -> ProcessResult {
        ProcessResult::Completed(
            format!(
                "gh version {text} (2025-01-01)\nhttps://github.com/cli/cli/releases/tag/v{text}\n"
            )
            .into_bytes(),
        )
    }

    fn done(text: &str) -> ProcessResult {
        ProcessResult::Completed(text.as_bytes().to_vec())
    }

    async fn status_after(results: Vec<ProcessResult>) -> (GhState, Vec<Vec<String>>) {
        let script = Script::new(results);
        let (_keep, stop) = tokio::sync::watch::channel(false);
        let state = status(&script, Instant::now() + SEND_SAFETY_LIMIT, stop.clone()).await;
        let asked = script.asked.lock().unwrap().clone();
        (state, asked)
    }

    /// What `gh auth status --active --hostname github.com --json hosts` printed on 2.106.0.
    const JSON_SIGNED_IN: &str = r#"{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"turtton","tokenSource":"keyring","scopes":"gist, read:gpg_key, read:org, repo, user:email, workflow, write:packages","gitProtocol":"https"}]}}"#;
    /// The same with `GH_TOKEN` set to a token that could not be checked (GitHub unreachable).
    const JSON_TOKEN_ERROR: &str = r#"{"hosts":{"github.com":[{"state":"error","error":"Post \"https://api.github.com/graphql\": dial tcp: lookup api.github.com: network is unreachable","active":true,"host":"github.com","login":"","tokenSource":"GH_TOKEN","gitProtocol":"https"}]}}"#;
    /// The text form of a working login (2.57.0 to 2.60.0, 2.80.0 and 2.106.0 print the same).
    const TEXT_SIGNED_IN: &str = "github.com\n  \u{2713} Logged in to github.com account turtton (keyring)\n  - Active account: true\n  - Git operations protocol: https\n  - Token: gho_************************************\n  - Token scopes: 'gist', 'repo'\n";
    const TEXT_SIGNED_OUT: &str =
        "You are not logged into any GitHub hosts. To log in, run: gh auth login\n";

    #[tokio::test]
    async fn gh_status_with_json_tells_signed_out_from_signed_in_and_from_unconfirmed() {
        let json = |output: &str| vec![version("2.81.0"), done(output)];
        let cases: Vec<(&str, Vec<ProcessResult>, GhState)> = vec![
            (
                "signed in",
                json(JSON_SIGNED_IN),
                GhState::SignedIn {
                    account: Some("turtton".into()),
                },
            ),
            (
                "nobody signed in",
                json(r#"{"hosts":{}}"#),
                GhState::SignedOut,
            ),
            (
                "another host only",
                json(r#"{"hosts":{"example.com":[]}}"#),
                GhState::SignedOut,
            ),
            (
                "an expired refresh token",
                json(
                    r#"{"hosts":{"github.com":[{"state":"refresh_expired","active":true,"login":"x"}]}}"#,
                ),
                GhState::SignedOut,
            ),
            (
                "GH_TOKEN that could not be checked",
                json(JSON_TOKEN_ERROR),
                GhState::Unconfirmed,
            ),
            (
                "success without a login",
                json(r#"{"hosts":{"github.com":[{"state":"success","active":true,"login":""}]}}"#),
                GhState::SignedIn { account: None },
            ),
            (
                "success with a login gh could not have printed",
                json(r#"{"hosts":{"github.com":[{"state":"success","login":"a b"}]}}"#),
                GhState::SignedIn { account: None },
            ),
            (
                "a timeout state",
                json(r#"{"hosts":{"github.com":[{"state":"timeout","active":true}]}}"#),
                GhState::Unconfirmed,
            ),
            (
                "a state nobody knows",
                json(r#"{"hosts":{"github.com":[{"state":"new-state"}]}}"#),
                GhState::Unconfirmed,
            ),
            (
                "not JSON",
                json("You are not logged in"),
                GhState::Unconfirmed,
            ),
            ("no hosts key", json(r#"{"other":1}"#), GhState::Unconfirmed),
            (
                "a failed run",
                vec![version("2.81.0"), ProcessResult::Failed(Vec::new())],
                GhState::Unconfirmed,
            ),
            (
                "an interrupted run",
                vec![version("2.81.0"), ProcessResult::Unconfirmed],
                GhState::Unconfirmed,
            ),
        ];
        for (name, results, expected) in cases {
            let (state, asked) = status_after(results).await;
            assert_eq!(state, expected, "{name}");
            assert_eq!(
                asked[1],
                [
                    "auth",
                    "status",
                    "--active",
                    "--hostname",
                    "github.com",
                    "--json",
                    "hosts"
                ],
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn gh_status_without_json_reads_the_text_and_tells_signed_out_from_unconfirmed() {
        for old in ["2.57.0", "2.59.0", "2.60.0", "2.80.0"] {
            let text = |result| vec![version(old), result];
            let cases: Vec<(&str, ProcessResult, GhState)> = vec![
                (
                    "signed in",
                    done(TEXT_SIGNED_IN),
                    GhState::SignedIn {
                        account: Some("turtton".into()),
                    },
                ),
                (
                    "signed in, no name in the text",
                    done("github.com\n  - Active account: true\n"),
                    GhState::SignedIn { account: None },
                ),
                (
                    "signed out",
                    ProcessResult::Failed(TEXT_SIGNED_OUT.as_bytes().to_vec()),
                    GhState::SignedOut,
                ),
                (
                    "a token gh could not check",
                    ProcessResult::Failed(
                        b"github.com\n  X Failed to log in to github.com using token (GH_TOKEN)\n  - Active account: true\n"
                            .to_vec(),
                    ),
                    GhState::Unconfirmed,
                ),
                (
                    "a failure with nothing to read",
                    ProcessResult::Failed(Vec::new()),
                    GhState::Unconfirmed,
                ),
                ("an interrupted run", ProcessResult::Unconfirmed, GhState::Unconfirmed),
            ];
            for (name, result, expected) in cases {
                let (state, asked) = status_after(text(result)).await;
                assert_eq!(state, expected, "{old}: {name}");
                assert_eq!(
                    asked[1],
                    ["auth", "status", "--active", "--hostname", "github.com"],
                    "{old}: the text form must not ask for --json"
                );
            }
        }
    }

    #[tokio::test]
    async fn gh_status_tells_a_missing_or_too_old_gh_from_a_signed_out_one() {
        // `gh` that is not there.
        let (state, asked) = status_after(vec![ProcessResult::NotFound]).await;
        assert_eq!((state, asked.len()), (GhState::Missing, 1));
        // 2.55.0 and 2.56.0 answer "unknown flag: --active" with exit 1, as a signed-out gh does:
        // only the version tells them apart, and nothing else is asked. 2.57.0 has the flag.
        for old in ["2.55.0", "2.56.0"] {
            let (state, asked) = status_after(vec![version(old)]).await;
            assert_eq!((state, asked.len()), (GhState::Outdated, 1), "{old}");
        }
        let (state, asked) = status_after(vec![
            version("2.57.0"),
            ProcessResult::Failed(
                b"You are not logged into any GitHub hosts. To log in, run: gh auth login\n"
                    .to_vec(),
            ),
        ])
        .await;
        assert_eq!((state, asked.len()), (GhState::SignedOut, 2));
        for unreadable in [
            done("not gh at all"),
            done(""),
            ProcessResult::Unconfirmed,
            ProcessResult::Failed(Vec::new()),
        ] {
            let (state, asked) = status_after(vec![unreadable]).await;
            assert_eq!((state, asked.len()), (GhState::Unconfirmed, 1));
        }
        // The version is compared as numbers, with a suffix tolerated.
        assert_eq!(
            parse_version(b"gh version 2.9.0 (2022-01-01)\n"),
            Some((2, 9, 0))
        );
        assert_eq!(
            parse_version(b"gh version 2.100.1-rc.2 (x)\n"),
            Some((2, 100, 1))
        );
        assert_eq!(parse_version(b"gh version 2.81\n"), None);
        assert!(parse_version(b"gh version 2.9.0").unwrap() < MIN_ACTIVE);
        assert!(parse_version(b"gh version 2.56.0").unwrap() < MIN_ACTIVE);
        assert!(parse_version(b"gh version 2.57.0").unwrap() >= MIN_ACTIVE);
        assert!(parse_version(b"gh version 2.81.0").unwrap() >= MIN_JSON);
        assert!(parse_version(b"gh version 2.80.9").unwrap() < MIN_JSON);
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
