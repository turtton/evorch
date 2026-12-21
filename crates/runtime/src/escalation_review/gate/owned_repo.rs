//! The owned-repository pass of the `auto` gate (ADR 0033): three `gh` writes to a
//! repository the authenticated account owns run without a model review.
//!
//! Everything here fails towards the ordinary review: a call that is not exactly one of
//! those commands, an environment that cannot be fixed, ownership that cannot be
//! confirmed or a probe that does not finish in time is reviewed as before. The pass
//! never refuses a call.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use event_bus::{DiagnosticSeverity, event::ESCALATION_VERDICT_OWNED_REPO};
use sandbox::SpawnLedger;
use tokio::time::Instant;
use tools::{
    ToolExecutionContext,
    tools::shell_escalation::{
        EscalationDecision, PinHost, PinnedDecision, PinnedEnv, PinnedLaunch, ShellAccess,
        ShellEscalationGate, ShellExecutionContext, ShellOperation,
    },
};

use super::SandboxEscalationGate;
use crate::sandbox_settings::EscalationSnapshot;

/// Added to the result of a refused call that only lacked a named repository.
pub(super) const OWNED_REPO_HINT: &str = "Hint: for `gh issue create`, `gh issue comment` and `gh pr comment`, name the repository with `--repo OWNER/REPO` (a comment may use its issue or pull request URL instead). The working directory is never used to find it, and such a call on a repository you own needs no review.";

const MAX_COMMAND_BYTES: usize = 32 * 1024;
const MAX_ANSWER_BYTES: usize = 64 * 1024;
/// One deadline for the whole ownership decision (both probes).
const DECISION_DEADLINE: Duration = Duration::from_secs(10);
const HOST: &str = "github.com";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Repo {
    owner: String,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    IssueCreate,
    IssueComment(u64),
    PrComment(u64),
}

impl Kind {
    fn label(self) -> String {
        match self {
            Self::IssueCreate => "issue create".into(),
            Self::IssueComment(number) => format!("issue comment {number}"),
            Self::PrComment(number) => format!("pr comment {number}"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Call {
    kind: Kind,
    repo: Repo,
    /// The fixed argument vector (without the program).
    args: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Pinned(Call),
    /// Every condition holds except that no repository is named.
    MissingRepo,
    Other,
}

fn is_owner(owner: &str) -> bool {
    let mut chars = owner.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && owner.len() <= 39
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn is_repo_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && name != "."
        && name != ".."
        && !name.ends_with(".git")
}

fn repo_of(owner: &str, name: &str) -> Option<Repo> {
    (is_owner(owner) && is_repo_name(name)).then(|| Repo {
        owner: owner.into(),
        name: name.into(),
    })
}

fn repo_spec(text: &str) -> Option<Repo> {
    let parts: Vec<&str> = text.split('/').collect();
    match parts.as_slice() {
        [owner, name] => repo_of(owner, name),
        [host, owner, name] if host.eq_ignore_ascii_case(HOST) => repo_of(owner, name),
        _ => None,
    }
}

fn number(text: &str) -> Option<u64> {
    let valid = text.len() <= 10
        && text.starts_with(|c: char| ('1'..='9').contains(&c))
        && text.chars().all(|c| c.is_ascii_digit());
    if valid { text.parse().ok() } else { None }
}

/// `https://github.com/OWNER/REPO/{issues|pull}/N`, exactly.
fn selector_url(text: &str, segment: &str) -> Option<(Repo, u64)> {
    let rest = text.strip_prefix("https://github.com/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [owner, name, kind, n] if *kind == segment => Some((repo_of(owner, name)?, number(n)?)),
        _ => None,
    }
}

/// The words of a command in a deliberately small subset of `sh` syntax, or `None`.
fn words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        '\0' => return None,
                        c => word.push(c),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '$' | '`' | '\\' | '\0' => return None,
                        c => word.push(c),
                    }
                }
            }
            '#' if started => word.push('#'),
            c if c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c) => {
                started = true;
                word.push(c);
            }
            _ => return None,
        }
    }
    if started {
        words.push(word);
    }
    Some(words)
}

#[derive(Default)]
struct Options {
    title: Option<String>,
    body: Option<String>,
    repo: Option<String>,
    labels: Vec<String>,
}

/// Splits the words after the subcommand into options and positional words.
fn options(rest: &[String], create: bool) -> Option<(Options, Vec<&str>)> {
    let mut found = Options::default();
    let mut positional = Vec::new();
    let mut index = 0;
    let value = |index: &mut usize| -> Option<String> {
        let next = rest.get(*index)?;
        *index += 1;
        (!next.starts_with('-')).then(|| next.clone())
    };
    while let Some(word) = rest.get(index) {
        index += 1;
        if !word.starts_with('-') {
            positional.push(word.as_str());
            continue;
        }
        let (name, given) = if let Some(long) = word.strip_prefix("--") {
            match long.split_once('=') {
                Some((name, given)) => (name, given.to_owned()),
                None => (long, value(&mut index)?),
            }
        } else {
            let name = match word.as_str() {
                "-t" => "title",
                "-b" => "body",
                "-l" => "label",
                "-R" => "repo",
                _ => return None,
            };
            (name, value(&mut index)?)
        };
        let slot = match name {
            "body" => &mut found.body,
            "repo" => &mut found.repo,
            "title" if create => &mut found.title,
            "label" if create && !given.is_empty() => {
                found.labels.push(given);
                continue;
            }
            _ => return None,
        };
        if slot.replace(given).is_some() {
            return None;
        }
    }
    Some((found, positional))
}

fn fixed_args(
    kind: Kind,
    repo: Option<&Repo>,
    title: Option<&str>,
    body: &str,
    labels: &[String],
) -> Vec<String> {
    let repo_arg = repo.map(|repo| format!("--repo={HOST}/{}/{}", repo.owner, repo.name));
    let mut args = Vec::new();
    match kind {
        Kind::IssueCreate => {
            args.extend(["issue".to_owned(), "create".to_owned()]);
            args.extend(repo_arg);
            args.push(format!("--title={}", title.unwrap_or_default()));
            args.push(format!("--body={body}"));
            args.extend(labels.iter().map(|label| format!("--label={label}")));
        }
        Kind::IssueComment(n) | Kind::PrComment(n) => {
            let noun = if matches!(kind, Kind::PrComment(_)) {
                "pr"
            } else {
                "issue"
            };
            args.extend([noun.to_owned(), "comment".to_owned(), n.to_string()]);
            args.extend(repo_arg);
            args.push(format!("--body={body}"));
        }
    }
    args
}

/// Any known secret pattern in the command text or in what would be run.
fn leaks_secret(command: &str, args: &[String]) -> bool {
    let redactor = secret_guard::SecretRedactor::from_env();
    let hit = |text: &str| {
        let fixed = secret_guard::redact_text_to_fixed_point(&redactor, text);
        fixed.replacements > 0 || fixed.omitted
    };
    hit(command) || args.iter().any(|arg| hit(arg)) || hit(&args.join("\n"))
}

fn parse(command: &str) -> Parsed {
    if command.len() > MAX_COMMAND_BYTES {
        return Parsed::Other;
    }
    parse_words(command).unwrap_or(Parsed::Other)
}

fn parse_words(command: &str) -> Option<Parsed> {
    let words = words(command)?;
    let [gh, noun, verb, rest @ ..] = words.as_slice() else {
        return None;
    };
    if gh != "gh" {
        return None;
    }
    let (pr, create) = match (noun.as_str(), verb.as_str()) {
        ("issue", "create") => (false, true),
        ("issue", "comment") => (false, false),
        ("pr", "comment") => (true, false),
        _ => return None,
    };
    let (options, positional) = options(rest, create)?;
    let body = options.body.filter(|body| !body.is_empty())?;
    let named = match options.repo.as_deref().map(repo_spec) {
        Some(None) => return None,
        Some(Some(repo)) => Some(repo),
        None => None,
    };
    let (kind, repo) = if create {
        if !positional.is_empty() || options.title.as_deref().is_none_or(str::is_empty) {
            return None;
        }
        (Kind::IssueCreate, named)
    } else {
        let [selector] = positional.as_slice() else {
            return None;
        };
        let (n, from_url) = if let Some(n) = number(selector) {
            (n, None)
        } else {
            let (repo, n) = selector_url(selector, if pr { "pull" } else { "issues" })?;
            (n, Some(repo))
        };
        let repo = match (named, from_url) {
            (Some(named), Some(url)) => {
                // The address and `--repo` must name the same repository.
                if !named.owner.eq_ignore_ascii_case(&url.owner)
                    || !named.name.eq_ignore_ascii_case(&url.name)
                {
                    return None;
                }
                Some(url)
            }
            (named, url) => url.or(named),
        };
        let kind = if pr {
            Kind::PrComment(n)
        } else {
            Kind::IssueComment(n)
        };
        (kind, repo)
    };
    let args = fixed_args(
        kind,
        repo.as_ref(),
        options.title.as_deref(),
        &body,
        &options.labels,
    );
    if leaks_secret(command, &args) {
        return None;
    }
    Some(match repo {
        Some(repo) => Parsed::Pinned(Call { kind, repo, args }),
        None => Parsed::MissingRepo,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unavailable {
    HostNotPinnable,
    HostChanged,
    NoPath,
    BadPath,
    NoGh,
    BadHost,
    NoLedger,
    NotStarted,
    #[cfg(not(target_os = "linux"))]
    Unsupported,
    Spawn,
    TimedOut,
    OutputLimit,
    Io,
    Exit,
    InvalidOutput,
    ReapUnconfirmed,
    NotOwned,
}

impl Unavailable {
    fn class(self) -> &'static str {
        match self {
            Self::HostNotPinnable => "host execution cannot be fixed",
            Self::HostChanged => "host wrapping changed the command",
            Self::NoPath => "no PATH",
            Self::BadPath => "PATH has an empty or relative entry",
            Self::NoGh => "gh not found",
            Self::BadHost => "GH_HOST is not github.com",
            Self::NoLedger => "no spawn ledger",
            Self::NotStarted => "deadline reached before launch",
            #[cfg(not(target_os = "linux"))]
            Self::Unsupported => "unsupported platform",
            Self::Spawn => "launch failed",
            Self::TimedOut => "deadline reached",
            Self::OutputLimit => "answer too long",
            Self::Io => "read failed",
            Self::Exit => "gh failed",
            Self::InvalidOutput => "unreadable answer",
            Self::ReapUnconfirmed => "child exit not confirmed",
            Self::NotOwned => "repository not owned",
        }
    }
}

/// The process environment, read exactly once per decision.
trait EnvSource: Send + Sync {
    fn capture(&self) -> Vec<(OsString, OsString)>;
}

struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn capture(&self) -> Vec<(OsString, OsString)> {
        std::env::vars_os().collect()
    }
}

fn resolve_gh(path: &OsStr) -> Result<String, Unavailable> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    if dirs.iter().any(|dir| !dir.is_absolute()) {
        return Err(Unavailable::BadPath);
    }
    for dir in dirs {
        let candidate = dir.join(format!("gh{}", std::env::consts::EXE_SUFFIX));
        #[cfg(windows)]
        let usable = windows_security::validate_executable(&candidate).is_ok();
        #[cfg(unix)]
        let usable = candidate
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
        if usable {
            return std::fs::canonicalize(candidate)
                .ok()
                .and_then(|path| path.into_os_string().into_string().ok())
                .ok_or(Unavailable::NoGh);
        }
    }
    Err(Unavailable::NoGh)
}

/// Fixes the program, directory and environment that both the checks and the run use.
async fn pin(host: PinHost<'_>, source: &dyn EnvSource) -> Result<PinnedLaunch, Unavailable> {
    let cwd = PathBuf::from("/");
    let wrapped = host
        .sandbox
        .wrap(sandbox::CommandSpec {
            program: "gh".into(),
            args: Vec::new(),
            cwd: Some(cwd.clone()),
            extra_env: host.extra_env.to_vec(),
        })
        .map_err(|_| Unavailable::HostNotPinnable)?;
    if wrapped.program != "gh" || !wrapped.args.is_empty() || wrapped.cwd.as_ref() != Some(&cwd) {
        return Err(Unavailable::HostChanged);
    }
    let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
    if wrapped.inherit_env {
        env.extend(source.capture());
    }
    env.extend(
        wrapped
            .env
            .into_iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value))),
    );
    env.extend(
        crate::pull_requests::source::ENV_SET
            .iter()
            .chain(&[("GH_TELEMETRY", "0")])
            .map(|(name, value)| (OsString::from(name), OsString::from(value))),
    );
    if env
        .get(OsStr::new("GH_HOST"))
        .is_some_and(|value| !value.is_empty() && value != HOST)
    {
        return Err(Unavailable::BadHost);
    }
    let path = env
        .get(OsStr::new("PATH"))
        .ok_or(Unavailable::NoPath)?
        .clone();
    let program = tokio::task::spawn_blocking(move || resolve_gh(&path))
        .await
        .map_err(|_| Unavailable::NoGh)??;
    Ok(PinnedLaunch {
        program,
        cwd,
        env: PinnedEnv::new(env),
    })
}

fn api_args(endpoint: &str) -> Vec<String> {
    ["api", "--hostname", HOST, endpoint]
        .map(str::to_owned)
        .to_vec()
}

fn login_of(answer: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(answer).ok()?;
    let login = value.get("login")?.as_str()?;
    (!login.trim().is_empty()).then(|| login.to_owned())
}

/// `Some(true)` only for the account's own repository or an organization repository
/// the account administers, under the name that was asked for.
fn owns(answer: &[u8], repo: &Repo, login: &str) -> Option<bool> {
    let value: serde_json::Value = serde_json::from_slice(answer).ok()?;
    let full_name = value.get("full_name")?.as_str()?;
    if !full_name.eq_ignore_ascii_case(&format!("{}/{}", repo.owner, repo.name)) {
        return Some(false);
    }
    let owner = value.get("owner")?;
    Some(match owner.get("type")?.as_str()? {
        "User" => owner.get("login")?.as_str()?.eq_ignore_ascii_case(login),
        "Organization" => {
            value
                .get("permissions")
                .and_then(|permissions| permissions.get("admin"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        }
        _ => false,
    })
}

/// Runs `gh` with the pinned launch and returns its standard output.
#[async_trait::async_trait]
trait GhRunner: Send + Sync {
    async fn run(
        &self,
        ledger: Option<&SpawnLedger>,
        launch: &PinnedLaunch,
        args: &[String],
        deadline: Instant,
    ) -> Result<Vec<u8>, Unavailable>;
}

async fn confirm(
    runner: &dyn GhRunner,
    ledger: Option<&SpawnLedger>,
    launch: &PinnedLaunch,
    repo: &Repo,
) -> Result<(), Unavailable> {
    let deadline = Instant::now() + DECISION_DEADLINE;
    let user = runner
        .run(ledger, launch, &api_args("user"), deadline)
        .await?;
    let login = login_of(&user).ok_or(Unavailable::InvalidOutput)?;
    let endpoint = format!("repos/{}/{}", repo.owner, repo.name);
    let answer = runner
        .run(ledger, launch, &api_args(&endpoint), deadline)
        .await?;
    match owns(&answer, repo, &login) {
        Some(true) => Ok(()),
        Some(false) => Err(Unavailable::NotOwned),
        None => Err(Unavailable::InvalidOutput),
    }
}

/// The result of `work` if it is ready before the deadline and still before it when
/// adopted. `Ok(None)` is work that finished too late; its child is already reaped.
/// The deadline wins a tie, so a result that is ready exactly at it is not used.
async fn until<T>(
    deadline: Instant,
    work: impl std::future::Future<Output = Result<T, Unavailable>>,
) -> Result<Option<T>, Unavailable> {
    let done = tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => return Err(Unavailable::TimedOut),
        done = work => done?,
    };
    Ok((Instant::now() < deadline).then_some(done))
}

/// A launch that fails with an unconfirmed cleanup may have left a child behind.
fn launch_failure(error: &std::io::Error) -> Unavailable {
    if sandbox::owned::launch_cleanup_unconfirmed(error) {
        Unavailable::ReapUnconfirmed
    } else if error.kind() == std::io::ErrorKind::TimedOut {
        Unavailable::TimedOut
    } else {
        Unavailable::Spawn
    }
}

/// The failure to report once the stop-and-wait of a failed probe is over.
fn settled(failure: Unavailable, waited: bool) -> Unavailable {
    if waited && failure != Unavailable::ReapUnconfirmed {
        failure
    } else {
        Unavailable::ReapUnconfirmed
    }
}

struct ProbeRunner;

#[async_trait::async_trait]
impl GhRunner for ProbeRunner {
    #[cfg(target_os = "linux")]
    async fn run(
        &self,
        ledger: Option<&SpawnLedger>,
        launch: &PinnedLaunch,
        args: &[String],
        deadline: Instant,
    ) -> Result<Vec<u8>, Unavailable> {
        use sandbox::{ledger::ChildKind, owned::OwnedChild};
        use std::process::Stdio;
        let ledger = ledger.ok_or(Unavailable::NoLedger)?;
        if Instant::now() >= deadline {
            return Err(Unavailable::NotStarted);
        }
        let mut command = launch.command(args);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Nothing ever sends on this channel: only the deadline ends the launch.
        let (_hold, stop) = tokio::sync::watch::channel(false);
        let mut child = OwnedChild::spawn_blocking_until(
            ledger.clone(),
            ChildKind::Probe,
            command,
            stop,
            deadline,
        )
        .await
        .map_err(|error| launch_failure(&error))?;
        let failure = if Instant::now() >= deadline {
            // A launch that was already underway may hand the child back late.
            Unavailable::TimedOut
        } else {
            match drive(&mut child, deadline).await {
                Driven::Answer(answer) => return Ok(answer),
                Driven::Reaped(failure) => return Err(failure),
                Driven::Stop(failure) => failure,
            }
        };
        // Ask it to stop, then always wait: the wait, not the kill, confirms the reap.
        let _ = child.kill();
        Err(settled(failure, child.wait().await.is_ok()))
    }

    #[cfg(not(target_os = "linux"))]
    async fn run(
        &self,
        _ledger: Option<&SpawnLedger>,
        _launch: &PinnedLaunch,
        _args: &[String],
        _deadline: Instant,
    ) -> Result<Vec<u8>, Unavailable> {
        Err(Unavailable::Unsupported)
    }
}

#[cfg(target_os = "linux")]
enum Driven {
    Answer(Vec<u8>),
    /// A failure after the child was waited for.
    Reaped(Unavailable),
    /// A failure that needs the child stopped and waited for.
    Stop(Unavailable),
}

#[cfg(target_os = "linux")]
async fn drive(child: &mut sandbox::owned::OwnedChild, deadline: Instant) -> Driven {
    use tokio::io::AsyncReadExt;
    let Some(stdout) = child.take_stdout() else {
        return Driven::Stop(Unavailable::Io);
    };
    // One byte more than accepted, only to see that the answer is too long.
    let mut stdout = stdout.take(MAX_ANSWER_BYTES as u64 + 1);
    let collected = until(deadline, async {
        tokio::try_join!(
            async {
                let mut answer = Vec::new();
                stdout
                    .read_to_end(&mut answer)
                    .await
                    .map_err(|_| Unavailable::Io)?;
                if answer.len() > MAX_ANSWER_BYTES {
                    return Err(Unavailable::OutputLimit);
                }
                Ok(answer)
            },
            async { child.wait().await.map_err(|_| Unavailable::ReapUnconfirmed) },
        )
    })
    .await;
    match collected {
        Ok(Some((answer, status))) if status.success() => Driven::Answer(answer),
        Ok(Some(_)) => Driven::Reaped(Unavailable::Exit),
        Ok(None) => Driven::Reaped(Unavailable::TimedOut),
        Err(failure) => Driven::Stop(failure),
    }
}

/// The seams of the pass: how `gh` runs and where the environment comes from.
pub(super) struct OwnedRepoPass {
    runner: Arc<dyn GhRunner>,
    env: Arc<dyn EnvSource>,
}

impl Default for OwnedRepoPass {
    fn default() -> Self {
        Self {
            runner: Arc::new(ProbeRunner),
            env: Arc::new(ProcessEnv),
        }
    }
}

impl SandboxEscalationGate {
    fn spawn_ledger(&self) -> Option<SpawnLedger> {
        self.runtime
            .as_ref()?
            .upgrade()?
            .spawn_ledger
            .get()
            .cloned()
    }

    fn not_used(&self, ctx: &ToolExecutionContext, why: Unavailable) {
        self.diagnose(
            ctx,
            DiagnosticSeverity::Info,
            &format!("owned-repository pass not used: {}", why.class()),
        );
    }

    async fn ordinary(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        execution: ShellExecutionContext<'_>,
        hint: bool,
    ) -> PinnedDecision {
        let decision = self
            .decide_execution(ctx, command, justification, execution)
            .await;
        let hint = (hint && matches!(decision, EscalationDecision::Deny { .. }))
            .then_some(OWNED_REPO_HINT);
        PinnedDecision::Gate { decision, hint }
    }

    /// The launch to run for `call`, or `None` to send it to the ordinary review.
    async fn pass(
        &self,
        ctx: &ToolExecutionContext,
        call: &Call,
        expected: EscalationSnapshot,
        host: PinHost<'_>,
    ) -> Option<PinnedLaunch> {
        let streak = self.denial_streak(ctx);
        if self
            .suspended_decision(ctx, "shell escalation", &streak)
            .is_some()
        {
            return None;
        }
        let launch = match pin(host, &*self.owned_repo.env).await {
            Ok(launch) => launch,
            Err(why) => {
                self.not_used(ctx, why);
                return None;
            }
        };
        let ledger = self.spawn_ledger();
        if let Err(why) = confirm(
            &*self.owned_repo.runner,
            ledger.as_ref(),
            &launch,
            &call.repo,
        )
        .await
        {
            self.not_used(ctx, why);
            return None;
        }
        // The answer may be used only if nothing it depended on moved meanwhile.
        if self.settings.reread(expected) != Some(expected)
            || self
                .suspended_decision(ctx, "shell escalation", &streak)
                .is_some()
        {
            return None;
        }
        self.diagnose(
            ctx,
            DiagnosticSeverity::Info,
            &format!(
                "{ESCALATION_VERDICT_OWNED_REPO}: {} {HOST}/{}/{}",
                call.kind.label(),
                call.repo.owner,
                call.repo.name
            ),
        );
        Some(launch)
    }

    pub(super) async fn pinned_decision(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        execution: ShellExecutionContext<'_>,
        host: PinHost<'_>,
    ) -> PinnedDecision {
        let eligible = cfg!(target_os = "linux")
            && execution.access == ShellAccess::Host
            && matches!(execution.operation, ShellOperation::Start);
        let expected = self
            .settings_snapshot(ctx)
            .filter(|settings| settings.mode == config::EscalationApproval::Auto);
        let parsed = if eligible && expected.is_some() {
            parse(command)
        } else {
            Parsed::Other
        };
        match (parsed, expected) {
            (Parsed::Pinned(call), Some(expected)) => {
                if let Some(launch) = self.pass(ctx, &call, expected, host).await {
                    return PinnedDecision::Run {
                        launch,
                        args: call.args,
                    };
                }
                self.ordinary(ctx, command, justification, execution, false)
                    .await
            }
            (Parsed::MissingRepo, _) => {
                self.ordinary(ctx, command, justification, execution, true)
                    .await
            }
            _ => {
                self.ordinary(ctx, command, justification, execution, false)
                    .await
            }
        }
    }
}

#[cfg(test)]
impl SandboxEscalationGate {
    fn with_owned_repo_seams(mut self, runner: Arc<dyn GhRunner>, env: Arc<dyn EnvSource>) -> Self {
        self.owned_repo = OwnedRepoPass { runner, env };
        self
    }
}

#[cfg(test)]
#[path = "owned_repo_tests.rs"]
mod tests;
