//! 編集成功後に、設定済みの外部 comment-checker を sandbox 内で実行する。

use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use config::CommentCheckerConfig;
use sandbox::exec::{ProcessLaunch, ProcessSpec};
use sandbox::{Sandbox, SpawnLedger};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{oneshot, watch};

use crate::ToolResult;

pub const DEFAULT_PROMPT: &str = "Review only comments added or changed by this edit. Avoid comments that merely restate the code. Preserve comments that explain rationale, external constraints, invariants, safety justification, required API documentation, license notices, or tool directives. {{comments}}";
pub const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
// Leave room for the quote wrapper and artifact notice in the final tail preview,
// including when the edit's diff already exceeds both output ceilings.
const WARNING_PREVIEW_BYTES: usize = crate::output::PREVIEW_BYTES / 4;
const WARNING_PREVIEW_LINES: usize = crate::output::PREVIEW_LINES / 4;

#[derive(Debug, Clone)]
pub struct PostEditInput {
    pub tool_name: &'static str,
    pub file_path: PathBuf,
    pub content: Option<String>,
    pub old_string: Option<String>,
    pub new_string: Option<String>,
    /// Pairs of an upstream `MultiEdit` input; `None` for `Write` and `Edit`.
    pub edits: Option<Vec<PostEditReplacement>>,
}

/// One old/new pair of an upstream `MultiEdit` input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostEditReplacement {
    pub old_string: String,
    pub new_string: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostEditOutcome {
    Pass,
    Warning {
        message: String,
    },
    Unavailable {
        reason: UnavailableReason,
        detail: String,
    },
    /// Detection facts from a physical capture boundary; used only when this
    /// diagnostic is adopted. Pass and discarded diagnostics never carry them.
    Protected {
        outcome: Box<PostEditOutcome>,
        replacements: usize,
        omitted: bool,
    },
}

fn diagnostic_outcome(
    outcome: PostEditOutcome,
    replacements: usize,
    omitted: bool,
) -> PostEditOutcome {
    if replacements == 0 && !omitted {
        outcome
    } else {
        PostEditOutcome::Protected {
            outcome: Box::new(outcome),
            replacements,
            omitted,
        }
    }
}

fn diagnostic_facts(mut outcome: PostEditOutcome) -> (PostEditOutcome, usize, bool) {
    let (mut replacements, mut omitted) = (0, false);
    while let PostEditOutcome::Protected {
        outcome: inner,
        replacements: count,
        omitted: was_omitted,
    } = outcome
    {
        outcome = *inner;
        replacements += count;
        omitted |= was_omitted;
    }
    (outcome, replacements, omitted)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    SpawnFailed,
    /// Signal termination has no exit code and is represented by -1.
    UnexpectedExitCode(i32),
    Timeout,
    Io,
    InputTooLarge,
    PreviousContentsUnavailable,
}

/// Advisory inspection only. The executor's wrapper authorizes the checker
/// subprocess separately; editing permission does not authorize process creation.
#[async_trait]
pub trait PostEditHook: Send + Sync {
    async fn check(&self, input: &PostEditInput) -> PostEditOutcome;

    /// Register the checker processes and their supervisors in the core's
    /// ledger. Hooks that start nothing ignore it.
    fn set_spawn_ledger(&self, _ledger: SpawnLedger) {}

    /// Wait for cancellation cleanup before releasing the run's workspace.
    async fn drain(&self) {}

    /// Stateful hooks share a one-shot notification across Write and Edit.
    fn take_unavailable_notification(&self) -> bool {
        true
    }
}

/// Fixed CLI invocation; sandbox and execution policy are supplied by the caller.
/// The binary and its dependencies must be visible inside that sandbox.
pub struct CommentChecker {
    sandbox: Arc<dyn Sandbox>,
    program: PathBuf,
    #[cfg(windows)]
    forbidden: Arc<[PathBuf]>,
    timeout: Duration,
    prompt: String,
    unavailable_notified: AtomicBool,
    supervisors: watch::Sender<usize>,
    ledger: RwLock<Option<SpawnLedger>>,
}

impl CommentChecker {
    /// Convenience for tests without a project. Production must supply both the
    /// original project and the active worktree to `resolve_with_roots`.
    pub fn resolve(sandbox: Arc<dyn Sandbox>, config: &CommentCheckerConfig) -> Option<Self> {
        Self::resolve_with_roots(sandbox, config, &[])
    }

    pub fn resolve_with_roots(
        sandbox: Arc<dyn Sandbox>,
        config: &CommentCheckerConfig,
        forbidden_roots: &[PathBuf],
    ) -> Option<Self> {
        if !config.enabled {
            return None;
        }
        let Some(roots) = verified_roots(forbidden_roots) else {
            tracing::warn!("comment-checker disabled: cannot verify forbidden roots");
            return None;
        };
        let program = if config.binary.contains(std::path::is_separator) {
            let program = executable_path(Path::new(&config.binary), &roots);
            if program.is_none() {
                tracing::warn!(binary = %config.binary, "comment-checker explicit path is unavailable, forbidden, or not executable");
            }
            program
        } else {
            resolve_in_path(&config.binary, std::env::var_os("PATH").as_deref(), &roots)
        }?;
        Some(Self {
            sandbox,
            program,
            #[cfg(windows)]
            forbidden: roots.into(),
            timeout: Duration::from_millis(config.timeout_ms),
            prompt: config
                .prompt
                .clone()
                .unwrap_or_else(|| DEFAULT_PROMPT.to_owned()),
            unavailable_notified: AtomicBool::new(false),
            supervisors: watch::channel(0).0,
            ledger: RwLock::new(None),
        })
    }
}

fn normalized_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            part => normalized.push(part.as_os_str()),
        }
    }
    Some(normalized)
}

fn verified_roots(roots: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let mut verified = Vec::with_capacity(roots.len() * 2);
    for root in roots {
        verified.push(normalized_absolute(root)?);
        verified.push(root.canonicalize().ok()?);
    }
    Some(verified)
}

fn under_forbidden_root(path: &Path, root: &Path) -> bool {
    #[cfg(unix)]
    {
        path.starts_with(root)
    }
    #[cfg(windows)]
    {
        // The root list includes both the supplied and canonical spelling.
        // The deny check deliberately treats case variants as the same path.
        path.components().count() >= root.components().count()
            && windows_security::overlap(path, root).unwrap_or(true)
    }
}

fn executable_path(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let normalized = normalized_absolute(path)?;
    if roots
        .iter()
        .any(|root| under_forbidden_root(path, root) || under_forbidden_root(&normalized, root))
    {
        return None;
    }
    // A candidate reached through an alias of a project directory is still
    // project-controlled, even if its final symlink points back outside it.
    for ancestor in path.ancestors().skip(1) {
        let resolved = ancestor.canonicalize().ok()?;
        if roots
            .iter()
            .any(|root| under_forbidden_root(&resolved, root))
        {
            return None;
        }
    }
    let canonical = path.canonicalize().ok()?;
    if roots
        .iter()
        .any(|root| under_forbidden_root(&canonical, root))
        || canonical.to_str().is_none()
    {
        return None;
    }
    #[cfg(windows)]
    {
        windows_security::validate_executable(&canonical).ok()?;
        Some(canonical)
    }
    #[cfg(unix)]
    {
        let metadata = canonical.metadata().ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(canonical)
    }
}

fn resolve_in_path(
    binary: &str,
    path: Option<&std::ffi::OsStr>,
    roots: &[PathBuf],
) -> Option<PathBuf> {
    let mut parts = Path::new(binary).components();
    if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
        return None;
    }
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| {
            let path = dir.join(binary);
            #[cfg(windows)]
            let path = if path.extension().is_none() {
                path.with_extension("exe")
            } else {
                path
            };
            executable_path(&path, roots)
        })
}

fn unavailable(reason: UnavailableReason, detail: impl ToString) -> PostEditOutcome {
    PostEditOutcome::Unavailable {
        reason,
        detail: detail.to_string(),
    }
}

/// Check the lower bound before tools duplicate their borrowed inputs. JSON
/// escaping and structural overhead are checked by the bounded writer below.
pub(crate) fn input_fits(path: &Path, parts: &[&str]) -> bool {
    parts
        .iter()
        .try_fold(path.as_os_str().len(), |size, part| {
            size.checked_add(part.len())
        })
        .is_some_and(|size| size <= MAX_INPUT_BYTES)
}

/// Every text of `input` that the checker receives.
fn input_parts(input: &PostEditInput) -> Vec<&str> {
    let mut parts = vec![
        input.content.as_deref().unwrap_or_default(),
        input.old_string.as_deref().unwrap_or_default(),
        input.new_string.as_deref().unwrap_or_default(),
    ];
    for edit in input.edits.iter().flatten() {
        parts.extend([edit.old_string.as_str(), edit.new_string.as_str()]);
    }
    parts
}

struct BoundedPayload(Vec<u8>);
impl io::Write for BoundedPayload {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_INPUT_BYTES - self.0.len() {
            return Err(io::Error::other("checker JSON input exceeds 2 MiB"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn payload(input: &PostEditInput) -> Result<Vec<u8>, PostEditOutcome> {
    #[derive(Serialize)]
    struct ToolInput<'a> {
        file_path: &'a Path,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        old_string: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        new_string: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        edits: &'a Option<Vec<PostEditReplacement>>,
    }
    #[derive(Serialize)]
    struct Payload<'a> {
        tool_name: &'static str,
        tool_input: ToolInput<'a>,
    }
    let parts = input_parts(input);
    if !input_fits(&input.file_path, &parts) {
        return Err(unavailable(
            UnavailableReason::InputTooLarge,
            "checker input exceeds 2 MiB",
        ));
    }
    let mut output = BoundedPayload(Vec::new());
    serde_json::to_writer(
        &mut output,
        &Payload {
            tool_name: input.tool_name,
            tool_input: ToolInput {
                file_path: &input.file_path,
                content: &input.content,
                old_string: &input.old_string,
                new_string: &input.new_string,
                edits: &input.edits,
            },
        },
    )
    .map_err(|error| {
        unavailable(
            if error.is_io() {
                UnavailableReason::InputTooLarge
            } else {
                UnavailableReason::Io
            },
            error,
        )
    })?;
    Ok(output.0)
}

// Only the supervisor owns the child. Dropping the tool future sends cancellation
// instead of dropping a child without an asynchronous wait/reap.
struct CancelOnDrop(Option<watch::Sender<bool>>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            let _ = cancel.send(true);
        }
    }
}

struct SupervisorFinished(watch::Sender<usize>);
impl Drop for SupervisorFinished {
    fn drop(&mut self) {
        self.0.send_modify(|active| *active -= 1);
    }
}

struct CapturedDiagnostic {
    message: String,
    replacements: usize,
    omitted: bool,
}

async fn capture_stderr(mut reader: impl AsyncRead + Unpin) -> io::Result<CapturedDiagnostic> {
    let redactor = secret_guard::SecretRedactor::from_env();
    let limit = redactor.max_credential_len().saturating_add(4);
    let mut retained = Vec::new();
    let mut overlap = Vec::new();
    let mut truncated = false;
    let mut buffer = [0; 8192];
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        let keep = n.min(MAX_STDERR_BYTES - retained.len());
        retained.extend_from_slice(&buffer[..keep]);
        let context = (n - keep).min(limit - overlap.len());
        overlap.extend_from_slice(&buffer[keep..keep + context]);
        truncated |= keep < n;
    }
    let raw = String::from_utf8_lossy(&retained);
    let leading = raw.trim_start();
    let display = leading.trim_end();
    let start = raw.len() - leading.len();
    let end = start + display.len();
    let right = [&raw[end..], &String::from_utf8_lossy(&overlap)].concat();
    let safe = secret_guard::project_window(&redactor, &raw[..start], display, &right);
    let mut message = safe.text;
    message.truncate(message.floor_char_boundary(MAX_STDERR_BYTES.max(raw.len())));
    if truncated {
        message.push_str("\n[comment-checker stderr truncated after 65536 bytes]");
    }
    Ok(CapturedDiagnostic {
        message,
        replacements: safe.replacements,
        omitted: safe.omitted,
    })
}

async fn supervise(
    command: ProcessLaunch,
    ledger: Option<SpawnLedger>,
    payload: Vec<u8>,
    deadline: tokio::time::Instant,
    mut cancel: watch::Receiver<bool>,
) -> PostEditOutcome {
    // Cancellation can arrive before this detached task first gets scheduled.
    if *cancel.borrow() || cancel.has_changed().is_err() {
        return unavailable(UnavailableReason::Io, "checker cancelled before launch");
    }
    if tokio::time::Instant::now() >= deadline {
        return unavailable(
            UnavailableReason::Timeout,
            "checker deadline elapsed before launch",
        );
    }
    // Always await the blocking owner through registration or retirement.
    // The Windows stage copy and pre-resume checks share this same deadline
    // and stop signal. Linux keeps the existing guard handshake.
    let spawned = command.spawn_until(ledger, &cancel, deadline).await;
    let mut child = match spawned {
        Ok(child) => child,
        Err(error)
            if error.kind() == io::ErrorKind::TimedOut
                && tokio::time::Instant::now() >= deadline =>
        {
            return unavailable(
                UnavailableReason::Timeout,
                "checker deadline elapsed during launch",
            );
        }
        Err(error) if error.kind() == io::ErrorKind::Interrupted && *cancel.borrow() => {
            return unavailable(UnavailableReason::Io, "checker cancelled during launch");
        }
        Err(error) => return unavailable(UnavailableReason::SpawnFailed, error),
    };
    let pipes = (child.take_stdin(), child.take_stdout(), child.take_stderr());
    let result = {
        let completion = async {
            let (Some(mut stdin), Some(mut stdout), Some(stderr)) = pipes else {
                return Err(io::Error::other("missing checker pipe"));
            };
            let write = async {
                let result = stdin.write_all(&payload).await;
                drop(stdin);
                // Unsupported files may be deliberately ignored by the CLI.
                match result {
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                    result => result,
                }
            };
            let discard = async { tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await };
            // A leader can exit while descendants still hold the pipes open;
            // waiting kills them before it reaps the leader.
            let wait = child.wait();
            let (_, _, stderr, status) =
                tokio::try_join!(write, discard, capture_stderr(stderr), wait)?;
            Ok((status, stderr))
        };
        tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => unavailable(UnavailableReason::Io, "checker cancelled"),
            result = tokio::time::timeout_at(deadline, completion) => match result {
                Err(_) => unavailable(UnavailableReason::Timeout, "checker exceeded its configured deadline"),
                Ok(Err(error)) => unavailable(UnavailableReason::Io, error),
                Ok(Ok((status, stderr))) => match status.code() {
                    Some(0) => PostEditOutcome::Pass,
                    Some(2) => diagnostic_outcome(
                        PostEditOutcome::Warning { message: stderr.message },
                        stderr.replacements, stderr.omitted),
                    code => diagnostic_outcome(
                        unavailable(UnavailableReason::UnexpectedExitCode(code.unwrap_or(-1)),
                            format!("checker exited with {status}: {}", stderr.message)),
                        stderr.replacements, stderr.omitted),
                },
            },
        }
    };
    // Includes timeout, cancellation, IO failure, and normal leader exit. Never
    // return until the direct child has been reaped; group cleanup precedes it.
    if let Err(error) = child.kill_and_wait().await {
        return unavailable(
            UnavailableReason::Io,
            format!("checker cleanup failed: {error}"),
        );
    }
    result
}

#[async_trait]
impl PostEditHook for CommentChecker {
    async fn check(&self, input: &PostEditInput) -> PostEditOutcome {
        let payload = match payload(input) {
            Ok(payload) => payload,
            Err(outcome) => return outcome,
        };
        let Some(program) = self.program.to_str() else {
            return unavailable(UnavailableReason::Io, "checker path is not UTF-8");
        };
        let cwd = input
            .file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let command = match self.sandbox.prepare_process(ProcessSpec::CommentChecker {
            program: program.to_owned(),
            prompt: self.prompt.clone(),
            cwd: cwd.to_path_buf(),
            #[cfg(windows)]
            forbidden: self.forbidden.clone(),
        }) {
            Ok(command) => command,
            Err(error) => return unavailable(UnavailableReason::Io, error),
        };
        let ledger = self
            .ledger
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let deadline = tokio::time::Instant::now() + self.timeout;
        let (cancel, cancelled) = watch::channel(false);
        let mut cancellation = CancelOnDrop(Some(cancel));
        let (send, receive) = oneshot::channel();
        self.supervisors.send_modify(|active| *active += 1);
        let finished = SupervisorFinished(self.supervisors.clone());
        let owner = ledger.clone();
        let supervisor = async move {
            let _finished = finished;
            let outcome = supervise(command, owner, payload, deadline, cancelled).await;
            let _ = send.send(outcome);
        };
        match SpawnLedger::admit_optional(ledger.as_ref()) {
            Ok(admission) => admission.spawn_worker("comment-checker", supervisor),
            Err(error) => return unavailable(UnavailableReason::SpawnFailed, error),
        }
        let result = receive
            .await
            .unwrap_or_else(|_| unavailable(UnavailableReason::Io, "checker supervisor stopped"));
        cancellation.0.take();
        result
    }

    fn set_spawn_ledger(&self, ledger: SpawnLedger) {
        *self
            .ledger
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ledger);
    }

    async fn drain(&self) {
        let mut supervisors = self.supervisors.subscribe();
        loop {
            if *supervisors.borrow_and_update() == 0 {
                return;
            }
            if supervisors.changed().await.is_err() {
                return;
            }
        }
    }

    fn take_unavailable_notification(&self) -> bool {
        !self.unavailable_notified.swap(true, Ordering::Relaxed)
    }
}

pub(crate) fn apply_unavailable(
    hook: &dyn PostEditHook,
    reason: UnavailableReason,
    detail: impl ToString,
    result: &mut ToolResult,
) {
    if !hook.take_unavailable_notification() {
        return;
    }
    let detail = detail.to_string();
    tracing::warn!(?reason, %detail, "comment-checker unavailable");
    result.detail.get_or_insert_with(|| serde_json::json!({}))["comment_checker"] =
        serde_json::json!({"outcome": "unavailable", "reason": reason, "detail": detail});
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn physical_window_checker_artifact() {
    use std::os::unix::fs::PermissionsExt;

    let (first, last) = ("orchard-", "anemometer");
    let value = [first, last].concat();
    if !crate::physical_window_tests::with_known_value(
        module_path!(),
        "physical_window_checker_artifact",
        &value,
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let checker_path = dir.path().join("checker");
    let diagnostic = dir.path().join("diagnostic");
    let filler = "x".repeat(MAX_STDERR_BYTES - first.len() - 1);
    std::fs::write(&diagnostic, [&filler, " ", &value].concat()).unwrap();
    std::fs::write(
        &checker_path,
        format!(
            "#!/bin/sh\ncat >/dev/null\ncat '{}' >&2\nexit 2\n",
            diagnostic.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&checker_path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = CommentCheckerConfig {
        enabled: true,
        binary: checker_path.to_str().unwrap().to_owned(),
        ..Default::default()
    };
    let checker =
        CommentChecker::resolve(Arc::new(sandbox::DirectSandbox::new_unchecked()), &config)
            .expect("checker configured");
    let input = PostEditInput {
        tool_name: "write",
        file_path: dir.path().join("edited"),
        content: Some("edited".to_owned()),
        old_string: None,
        new_string: None,
        edits: None,
    };
    let mut result = ToolResult::success("edited");
    apply_post_edit(&checker, &input, &mut result).await;
    let detail = &result.detail.as_ref().unwrap()["comment_checker"];
    let path = detail["output_artifact"]["path"]
        .as_str()
        .expect("diagnostic artifact");
    let saved = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(
        !saved.contains(first),
        "quoted diagnostic contains fragment"
    );
    assert!(
        !result.content.contains(first),
        "diagnostic preview contains fragment"
    );
    assert!(
        !detail["message"].as_str().unwrap().contains(first),
        "detail contains fragment"
    );
    assert!(
        result.has_agent_redactions(),
        "diagnostic did not note projection"
    );
    assert!(
        saved.contains("stderr truncated after 65536 bytes"),
        "missing physical cap notice"
    );

    let mut many = ToolResult::success("edited");
    apply_post_edit_many(
        &checker,
        &[input.clone(), input.clone()],
        &mut many,
        WarningPlacement::DetailOnly,
    )
    .await;
    let detail = &many.detail.as_ref().unwrap()["comment_checker"];
    let path = detail["output_artifact"]["path"]
        .as_str()
        .expect("combined diagnostic artifact");
    let saved = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(
        !saved.contains(first),
        "combined diagnostic contains fragment"
    );
    assert!(
        many.content == "edited" && many.has_agent_redactions(),
        "artifact-only fact was not adopted"
    );

    std::fs::write(
        &checker_path,
        format!(
            "#!/bin/sh\ncat >/dev/null\ncat '{}' >&2\nexit 0\n",
            diagnostic.display()
        ),
    )
    .unwrap();
    let mut passed = ToolResult::success("edited");
    apply_post_edit(&checker, &input, &mut passed).await;
    assert!(
        passed.content == "edited" && passed.detail.is_none(),
        "pass diagnostic was adopted"
    );
    assert!(!passed.has_agent_redactions(), "pass diagnostic notified");

    std::fs::write(
        &checker_path,
        format!(
            "#!/bin/sh\ncat >/dev/null\ncat '{}' >&2\nexit 1\n",
            diagnostic.display()
        ),
    )
    .unwrap();
    let mut unexpected = ToolResult::success("edited");
    apply_post_edit(&checker, &input, &mut unexpected).await;
    assert!(
        unexpected.has_agent_redactions(),
        "unexpected exit lost adopted diagnostic fact"
    );
    assert!(
        !unexpected
            .detail
            .as_ref()
            .unwrap()
            .to_string()
            .contains(first),
        "unexpected exit contains fragment"
    );
    let mut suppressed = ToolResult::success("edited");
    apply_post_edit(&checker, &input, &mut suppressed).await;
    assert!(
        suppressed.detail.is_none() && !suppressed.has_agent_redactions(),
        "unadopted diagnostic notified"
    );
}

#[cfg(test)]
#[tokio::test]
async fn physical_window_checker_keeps_old_non_secret_decoder_trim_and_notice() {
    for length in [MAX_STDERR_BYTES - 1, MAX_STDERR_BYTES, MAX_STDERR_BYTES + 1] {
        let mut input = vec![b'x'; length];
        input[0] = b' ';
        input[length - 2] = 0xff;
        input[length - 1] = b' ';
        let raw = String::from_utf8_lossy(&input[..length.min(MAX_STDERR_BYTES)]);
        let mut expected = raw.trim().to_owned();
        if length > MAX_STDERR_BYTES {
            expected.push_str("\n[comment-checker stderr truncated after 65536 bytes]");
        }
        let captured = capture_stderr(input.as_slice()).await.unwrap();
        assert!(captured.message == expected, "ordinary diagnostic changed");
        assert!(
            captured.replacements == 0 && !captured.omitted,
            "ordinary diagnostic gained a replacement"
        );
    }
}

/// Where a checker warning is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningPlacement {
    /// After the tool's own output, where the model reads it. The result's
    /// `detail` records it as well.
    AppendToContent,
    /// Only in the result's `detail`; the tool's output is left as it is.
    DetailOnly,
}

/// A checker diagnostic with control markers escaped and secrets redacted,
/// and the number of redacted spans.
fn safe_warning(message: &str) -> (String, usize) {
    let message = crate::sanitize::escape_control_markers(message);
    let safe = secret_guard::SecretRedactor::from_env().redact(&message);
    (safe.text, safe.count)
}

/// One file's diagnostic within a warning. `path` labels it when one warning
/// covers several files.
struct WarningSection<'a> {
    path: Option<&'a Path>,
    text: &'a str,
}

/// `text` cut to at most `max_bytes` bytes and `max_lines` lines.
fn cut(text: &str, max_bytes: usize, max_lines: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if let Some((index, _)) = text[..end]
        .match_indices('\n')
        .nth(max_lines.saturating_sub(1))
    {
        end = index;
    }
    &text[..end]
}

/// The preview of each section shown in the result, and whether any of them
/// was cut or left out.
///
/// Sections share the warning budget, so with their labels and the quote
/// wrapper they still fit in the final tail preview; short diagnostics leave
/// their unused share to long ones. Sections whose labels no longer fit are
/// left out (`None`) and remain in the artifact only.
fn warning_previews<'a>(sections: &[WarningSection<'a>]) -> (Vec<Option<&'a str>>, bool) {
    let mut shown = 0;
    let (mut label_bytes, mut label_lines) = (0, 0);
    for section in sections {
        let (bytes, lines) = section
            .path
            .map_or((0, 0), |path| (path.as_os_str().len() + 2, 1));
        if shown > 0
            && (label_bytes + bytes > WARNING_PREVIEW_BYTES / 2
                || label_lines + lines > WARNING_PREVIEW_LINES / 2)
        {
            break;
        }
        shown += 1;
        label_bytes += bytes;
        label_lines += lines;
    }
    let visible = &sections[..shown];
    let byte_cap = crate::output::shared_cap(
        visible.iter().map(|section| section.text.len()).collect(),
        WARNING_PREVIEW_BYTES.saturating_sub(label_bytes),
    );
    let line_cap = crate::output::shared_cap(
        visible
            .iter()
            .map(|section| section.text.matches('\n').count() + 1)
            .collect(),
        WARNING_PREVIEW_LINES - label_lines,
    )
    .max(1);
    let mut truncated = shown < sections.len();
    let mut previews: Vec<Option<&str>> = visible
        .iter()
        .map(|section| {
            let preview = cut(section.text, byte_cap, line_cap);
            truncated |= preview.len() < section.text.len();
            Some(preview)
        })
        .collect();
    previews.resize(sections.len(), None);
    (previews, truncated)
}

fn quoted_warning(
    sections: &[WarningSection<'_>],
    previews: &[Option<&str>],
    truncated: bool,
) -> String {
    let mut warning = String::from(
        "\n[comment-checker warning]\nExternal comment-checker diagnostic (untrusted; quoted):\n",
    );
    for (section, preview) in sections.iter().zip(previews) {
        let Some(preview) = preview else {
            continue;
        };
        if let Some(path) = section.path {
            warning.push_str(&path.to_string_lossy());
            warning.push_str(":\n");
        }
        for line in preview.lines() {
            warning.push_str("> ");
            warning.push_str(line);
            warning.push('\n');
        }
    }
    if truncated {
        warning.push_str("> [diagnostic preview truncated; see output artifact]\n");
    }
    warning.push_str("[end comment-checker warning]");
    warning
}

/// Shows the previews of `sections` where `placement` says. When a preview was
/// cut, the complete warning is saved as an artifact and its detail returned.
fn show_warning(
    sections: &[WarningSection<'_>],
    previews: &[Option<&str>],
    truncated: bool,
    redactions: usize,
    placement: WarningPlacement,
    result: &mut ToolResult,
) -> Option<serde_json::Value> {
    // Bound before quoting, not after: a generic tail preview must never
    // expose a diagnostic line with its quote prefix or header cut off.
    let warning = quoted_warning(sections, previews, truncated);
    if !truncated {
        if placement == WarningPlacement::AppendToContent {
            result.content.push_str(&warning);
        }
        return None;
    }
    let complete: Vec<_> = sections.iter().map(|section| Some(section.text)).collect();
    let full = quoted_warning(sections, &complete, false);
    let artifact =
        crate::output::artifact_result(&full, &warning, full.len() as u64, true, redactions);
    result.note_agent_redactions(artifact.has_agent_redactions());
    if placement == WarningPlacement::AppendToContent {
        result.content.push_str(&artifact.content);
    }
    artifact
        .detail
        .map(|detail| detail["output_artifact"].clone())
}

pub(crate) async fn apply_post_edit(
    hook: &dyn PostEditHook,
    input: &PostEditInput,
    result: &mut ToolResult,
) {
    let (outcome, captured, omitted) = diagnostic_facts(hook.check(input).await);
    match outcome {
        PostEditOutcome::Pass => {}
        PostEditOutcome::Warning { message } => {
            let (text, redactions) = safe_warning(&message);
            let redactions = redactions + captured;
            result.note_agent_redactions(redactions > 0);
            result.note_agent_omission(omitted);
            let sections = [WarningSection {
                path: None,
                text: &text,
            }];
            let (previews, truncated) = warning_previews(&sections);
            let preview = previews[0].unwrap_or_default();
            let mut detail = serde_json::json!({"outcome": "warning", "message": preview});
            if let Some(artifact) = show_warning(
                &sections,
                &previews,
                truncated,
                redactions,
                WarningPlacement::AppendToContent,
                result,
            ) {
                detail["output_artifact"] = artifact;
            }
            result.detail.get_or_insert_with(|| serde_json::json!({}))["comment_checker"] = detail;
        }
        PostEditOutcome::Unavailable { reason, detail } => {
            if hook.take_unavailable_notification() {
                tracing::warn!(?reason, %detail, "comment-checker unavailable");
                result.note_agent_redactions(captured > 0);
                result.note_agent_omission(omitted);
                result.detail.get_or_insert_with(|| serde_json::json!({}))["comment_checker"] = serde_json::json!({"outcome": "unavailable", "reason": reason, "detail": detail});
            }
        }
        PostEditOutcome::Protected { .. } => unreachable!("diagnostic facts already removed"),
    }
}

/// Checks every file one tool call changed and reports them together under
/// `detail.comment_checker`, so no file's outcome replaces another's.
///
/// As for a single edit, a call whose files all pass reports nothing, and only
/// the first unavailable check may use the hook's one-shot notification. When
/// a warning or that notification is reported, `files` lists every input with
/// its own outcome, and `outcome` is `warning` if any file warned.
pub(crate) async fn apply_post_edit_many(
    hook: &dyn PostEditHook,
    inputs: &[PostEditInput],
    result: &mut ToolResult,
    placement: WarningPlacement,
) {
    let mut files = Vec::with_capacity(inputs.len());
    let mut warnings: Vec<(usize, &Path, String)> = Vec::new();
    let mut redactions = 0;
    let mut first_unavailable = true;
    let mut notice = None;
    for input in inputs {
        let outcome = if input_fits(&input.file_path, &input_parts(input)) {
            hook.check(input).await
        } else {
            unavailable(
                UnavailableReason::InputTooLarge,
                "checker input exceeds 2 MiB",
            )
        };
        let path = input.file_path.to_string_lossy();
        let (outcome, captured, omitted) = diagnostic_facts(outcome);
        match outcome {
            PostEditOutcome::Pass => {
                files.push(serde_json::json!({"path": path, "outcome": "pass"}));
            }
            PostEditOutcome::Warning { message } => {
                let (text, count) = safe_warning(&message);
                redactions += count + captured;
                result.note_agent_omission(omitted);
                warnings.push((files.len(), input.file_path.as_path(), text));
                files.push(serde_json::json!({"path": path, "outcome": "warning"}));
            }
            PostEditOutcome::Unavailable { reason, detail } => {
                if std::mem::take(&mut first_unavailable) && hook.take_unavailable_notification() {
                    result.note_agent_redactions(captured > 0);
                    result.note_agent_omission(omitted);
                    tracing::warn!(?reason, %detail, "comment-checker unavailable");
                    notice = Some((reason.clone(), detail));
                }
                files.push(
                    serde_json::json!({"path": path, "outcome": "unavailable", "reason": reason}),
                );
            }
            PostEditOutcome::Protected { .. } => unreachable!("diagnostic facts already removed"),
        }
    }
    if warnings.is_empty() && notice.is_none() {
        return;
    }
    let outcome = if warnings.is_empty() {
        "unavailable"
    } else {
        "warning"
    };
    let mut summary = serde_json::json!({"outcome": outcome});
    if let Some((reason, detail)) = notice {
        summary["reason"] = serde_json::json!(reason);
        summary["detail"] = serde_json::json!(detail);
    }
    if !warnings.is_empty() {
        result.note_agent_redactions(redactions > 0);
        let sections: Vec<_> = warnings
            .iter()
            .map(|(_, path, text)| WarningSection {
                path: Some(*path),
                text: text.as_str(),
            })
            .collect();
        let (previews, truncated) = warning_previews(&sections);
        for ((index, ..), preview) in warnings.iter().zip(&previews) {
            if let Some(preview) = preview {
                files[*index]["message"] = serde_json::json!(preview);
            }
        }
        if let Some(artifact) = show_warning(
            &sections, &previews, truncated, redactions, placement, result,
        ) {
            summary["output_artifact"] = artifact;
        }
    }
    summary["files"] = serde_json::Value::Array(files);
    result.detail.get_or_insert_with(|| serde_json::json!({}))["comment_checker"] = summary;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Warning(String);

    #[async_trait::async_trait]
    impl PostEditHook for Warning {
        async fn check(&self, _: &PostEditInput) -> PostEditOutcome {
            PostEditOutcome::Warning {
                message: self.0.clone(),
            }
        }
    }

    #[tokio::test]
    async fn checker_passes_replacement_provenance_to_its_returned_warning() {
        let fixture = ["gh", "p_", &"a".repeat(36)].concat();
        let input = PostEditInput {
            tool_name: "write",
            file_path: PathBuf::from("fixture.txt"),
            content: Some("safe".into()),
            old_string: None,
            new_string: None,
            edits: None,
        };
        for (warning, replaced) in [
            (fixture.clone(), true),
            ("[REDACTED:github-token]".into(), false),
        ] {
            let mut result = ToolResult::success("wrote file");
            apply_post_edit(&Warning(warning), &input, &mut result).await;
            assert!(!result.content.contains(&fixture));
            assert!(result.content.contains("[REDACTED:github-token]"));
            assert_eq!(result.has_agent_redactions(), replaced);
        }
    }

    #[cfg(unix)]
    fn executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn path_search_finds_first_executable_and_skips_invalid_entries() {
        let dir = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["absent", "non-executable", "directory", "first", "second"]
            .map(|part| dir.path().join(part))
            .into();
        for root in &roots {
            std::fs::create_dir(root).unwrap();
        }
        std::fs::write(roots[1].join("checker"), "not executable").unwrap();
        std::fs::create_dir(roots[2].join("checker")).unwrap();
        executable(&roots[3].join("checker"));
        executable(&roots[4].join("checker"));
        let path = std::env::join_paths(&roots).unwrap();
        assert_eq!(
            resolve_in_path("checker", Some(&path), &[]),
            Some(roots[3].join("checker").canonicalize().unwrap())
        );
        assert_eq!(resolve_in_path("missing", Some(&path), &[]), None);
        assert_eq!(resolve_in_path("checker", None, &[]), None);
    }

    #[cfg(unix)]
    #[test]
    fn relative_and_empty_path_entries_and_explicit_relative_paths_are_rejected() {
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();
        executable(&dir.path().join("checker"));
        let relative = dir.path().strip_prefix(&cwd).unwrap();
        let path = std::env::join_paths([relative]).unwrap();
        assert_eq!(resolve_in_path("checker", Some(&path), &[]), None);
        let local = tempfile::NamedTempFile::new_in(&cwd).unwrap();
        executable(local.path());
        let name = local.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(
            resolve_in_path(name, Some(std::ffi::OsStr::new("")), &[]),
            None
        );
        assert_eq!(executable_path(&relative.join("checker"), &[]), None);
    }

    #[test]
    #[cfg_attr(
        target_vendor = "apple",
        ignore = "APFS refuses file names that are not UTF-8"
    )]
    #[cfg(unix)]
    fn path_search_supports_spaces_symlinks_and_non_utf8_path_entries() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        let unusual = dir
            .path()
            .join(std::ffi::OsString::from_vec(b"space \xff".to_vec()));
        std::fs::create_dir(&unusual).unwrap();
        executable(&dir.path().join("real checker"));
        std::os::unix::fs::symlink(dir.path().join("real checker"), unusual.join("checker"))
            .unwrap();
        let path = std::env::join_paths([unusual]).unwrap();
        assert_eq!(
            resolve_in_path("checker", Some(&path), &[]),
            Some(dir.path().join("real checker").canonicalize().unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_candidates_and_symlinks_in_either_direction_are_forbidden() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let worktree = dir.path().join("worktree");
        let installed = dir.path().join("installed");
        for root in [&project, &worktree, &installed] {
            std::fs::create_dir(root).unwrap();
            executable(&root.join("checker"));
        }
        let roots = verified_roots(&[project.clone(), worktree.clone()]).unwrap();
        std::os::unix::fs::symlink(project.join("checker"), installed.join("project-link"))
            .unwrap();
        std::os::unix::fs::symlink(installed.join("checker"), worktree.join("external-link"))
            .unwrap();
        for path in [
            project.join("checker"),
            worktree.join("checker"),
            installed.join("project-link"),
            worktree.join("external-link"),
        ] {
            assert_eq!(executable_path(&path, &roots), None, "{}", path.display());
        }
        let path = std::env::join_paths([&project, &worktree, &installed]).unwrap();
        assert_eq!(
            resolve_in_path("checker", Some(&path), &roots),
            Some(installed.join("checker"))
        );
        assert!(verified_roots(&[dir.path().join("missing")]).is_none());
        assert!(verified_roots(&[PathBuf::from("relative")]).is_none());
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&project, &alias).unwrap();
        let project_outside_link = project.join("external-link");
        std::os::unix::fs::symlink(installed.join("checker"), &project_outside_link).unwrap();
        assert_eq!(executable_path(&alias.join("external-link"), &roots), None);
        let aliased_roots = verified_roots(&[alias]).unwrap();
        assert_eq!(
            executable_path(&project.join("checker"), &aliased_roots),
            None
        );
    }
}
