//! Linking the pull request a thread opened with its own `gh pr create` (ADR 0043).
//!
//! The observer only decides *whether to ask*: a shell call that is exactly an accepted
//! `gh pr create` (see [`crate::pull_requests::auto_link`]), whose complete output names one pull
//! request that became a presented candidate. Everything after that is a check against what
//! GitHub and the disk say, and any check that does not pass leaves the pull request a
//! candidate: there is no retry, no new state and no notice.
//!
//! The checks, in order: tracking is on and the call can be named; the thread did not link or
//! unlink this pull request; GitHub's answer is about this pull request, was made by the
//! account that is asking and was created while the call ran (or, for an "already exists"
//! answer, is the open pull request GitHub's own message names); the checkout the call ran in is
//! on that pull request's head branch; and, inside the write itself, tracking is still on and the
//! candidate is still presented.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use event_bus::{Event, EventMeta, PullRequestEvent};
use serde_json::Value;
use storage::StorageError;
use storage::pull_requests::{
    AutoLinkOutcome, AutoLinkPullRequest, LinkEndReason, LinkSource, PullRequestCandidate,
    PullRequestKey, PullRequestState, link_source_id_is_valid,
};

use super::{Inner, Stage};
use crate::pull_requests::auto_link::{ExistsNotice, create_form};
use crate::pull_requests::{CheckoutResolution, PullRequestOrigin};

/// Most automatic links asked about at once. A third one is left a candidate.
const MAX_CONCURRENT: usize = 2;

/// How far GitHub's clock and ours may differ, and how late the output of a call may be seen.
const CREATED_AT_SKEW: Duration = Duration::from_secs(60);

/// How long the look for the checkout may take.
const CHECKOUT_BUDGET: Duration = Duration::from_secs(5);

/// The longest live output of a job taken as the whole of it. A job's output reaches the bus in
/// events of at most 32 KiB; a shorter one cannot have been cut into several.
const JOB_TEXT_LIMIT: u64 = 32 * 1024 - 4;

/// Most events of one job's output kept for one call.
const JOB_EVENTS_MAX: usize = 16;

/// A text the live output replaces or cuts: it is not what the command printed.
const LIVE_PREVIEW_MARKS: &[&str] = &[
    tools::tools::shell::LIVE_OUTPUT_OVERSIZED_LINE_NOTICE,
    "[REDACTED:",
    "\u{fffd}",
];

/// An accepted call that has started and not been seen finishing.
#[derive(Debug, Clone)]
pub(super) struct CreatingCall {
    /// Where the shell was when it ran `gh`: the literal `cd`, or the directory it started in.
    pub(super) dir: PathBuf,
    /// When the call started (the time of its `ToolStarted` event).
    pub(super) started: SystemTime,
}

/// A call whose complete output named one pull request.
#[derive(Debug, Clone)]
pub(super) struct FinishedCall {
    pub(super) key: PullRequestKey,
    pub(super) notice: Option<ExistsNotice>,
    pub(super) call: CreatingCall,
    /// When the call ended, from the events' own clock.
    pub(super) ended: SystemTime,
}

/// The call of a shell `ToolStarted` when it is exactly an accepted `gh pr create` that nothing
/// else could have written the output of. `None` for everything else (the pull request then
/// stays a candidate).
pub(super) fn accept_call(
    input: &Value,
    meta: &EventMeta,
    shares_gh_auth: impl FnOnce() -> bool,
) -> Option<CreatingCall> {
    let command = input.get("command")?.as_str()?;
    let args_empty = match input.get("args") {
        None | Some(Value::Null) => true,
        Some(Value::Array(args)) => args.is_empty(),
        Some(_) => false,
    };
    if !args_empty
        || input.get("interactive").and_then(Value::as_bool) == Some(true)
        || input.get("sandbox_access").and_then(Value::as_str) != Some("unsandboxed")
    {
        return None;
    }
    let form = create_form(command)?;
    let dir = match form.dir {
        Some(dir) => dir,
        None => input.get("cwd")?.as_str()?.to_owned(),
    };
    let dir = PathBuf::from(dir);
    if !dir.is_absolute() || !shares_gh_auth() {
        return None;
    }
    Some(CreatingCall {
        dir,
        started: meta.wall_clock,
    })
}

fn complete_text(text: &str) -> bool {
    !LIVE_PREVIEW_MARKS.iter().any(|mark| text.contains(mark))
}

/// The output of a call that finished in one piece: the text after the `exit_code` header, when
/// the call ran `gh` to its end. A refusal before the run, a start that failed, a timeout, a cut
/// result and a cancelled or killed command (`exit_code: -1`) have no such header or a detail,
/// or carry a code that is not one `gh` returned, and are not taken. The code comes back with the
/// text; [`code_fits_output`] says whether the two belong together.
pub(super) fn sync_text(
    output: Option<&str>,
    detail: Option<&Value>,
    is_error: bool,
) -> Option<(i32, String)> {
    if detail.is_some() {
        return None;
    }
    let (header, body) = output?.split_once('\n')?;
    let code: i32 = header.strip_prefix("exit_code: ")?.parse().ok()?;
    if code < 0 || is_error != (code != 0) || body.starts_with("timed out after") {
        return None;
    }
    complete_text(body).then(|| (code, body.to_owned()))
}

/// Whether the exit code is the one `gh pr create` has with this output: 0 when it created a
/// pull request, 1 when it said one already exists. Any other code (a signal, a failure after the
/// address was printed, a notice with a success) is not a creation to rely on.
pub(super) fn code_fits_output(code: i32, notice: bool) -> bool {
    if notice { code == 1 } else { code == 0 }
}

/// The events of one job's live output, held while they continue each other from the first byte.
#[derive(Debug, Default)]
pub(super) struct JobText {
    text: String,
    end: u64,
    events: usize,
}

impl JobText {
    /// Takes the event that starts at `offset`. `false` when it does not continue the output (the
    /// first one does not start at 0, a part is missing) or the output is too long or in too many
    /// events to be taken as the whole; the call is then dropped.
    pub(super) fn push(&mut self, offset: u64, chunk: &str) -> bool {
        if offset != self.end || self.events >= JOB_EVENTS_MAX {
            return false;
        }
        self.events += 1;
        self.end += chunk.len() as u64;
        if self.end > JOB_TEXT_LIMIT {
            return false;
        }
        self.text.push_str(chunk);
        true
    }

    /// The whole output and the exit code, when the job ended the way `gh` ends (code 0, or a
    /// positive code) and nothing in it was replaced.
    pub(super) fn into_text(self, status: &str, exit_code: Option<i32>) -> Option<(i32, String)> {
        let code = match (status, exit_code) {
            ("completed", Some(0)) => 0,
            ("failed", Some(code)) if code > 0 => code,
            _ => return None,
        };
        complete_text(&self.text).then_some((code, self.text))
    }
}

/// When a job ended, from the clock of the event that reported it and the job's own end time on
/// the monotonic clock. `None` when the job did not say.
pub(super) fn job_ended(meta: &EventMeta, ended_at: Option<Duration>) -> Option<SystemTime> {
    let ago = meta.monotonic.checked_sub(ended_at?)?;
    meta.wall_clock.checked_sub(ago)
}

fn nanos(time: SystemTime) -> Option<i64> {
    i64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

/// Whether the head the "already exists" message names is the head of `origin`.
fn names_head(head: &str, origin: &PullRequestOrigin) -> bool {
    match head.split_once(':') {
        Some((owner, branch)) => {
            branch == origin.head_branch
                && origin
                    .head_repository
                    .as_deref()
                    .and_then(|repository| repository.split_once('/'))
                    .is_some_and(|(head_owner, _)| head_owner.eq_ignore_ascii_case(owner))
        }
        None => {
            head == origin.head_branch
                && origin.head_repository.as_deref() == Some(origin.canonical.repository.as_str())
        }
    }
}

/// Why a pull request was left a candidate. Only for the log.
#[derive(Debug)]
#[allow(dead_code)]
enum Skip {
    Disabled,
    Unnamed,
    Decided,
    Origin(String),
    Mismatch(&'static str),
    Window,
    Checkout(String),
    Written(&'static str),
    Storage(String),
}

/// Releases a pull request's place among the automatic links in progress.
struct Place {
    inner: std::sync::Arc<Inner>,
    entry: (String, PullRequestKey),
}

impl Drop for Place {
    fn drop(&mut self) {
        self.inner.lock().auto_linking.remove(&self.entry);
    }
}

/// What the observer hands over once a candidate was presented for a finished call.
pub(super) struct AutoLinkRequest {
    pub(super) thread: String,
    pub(super) run_id: String,
    pub(super) call_id: String,
    pub(super) candidate: PullRequestCandidate,
    pub(super) finished: FinishedCall,
}

impl Inner {
    /// Starts the checks for `request` unless two are running already, or this very pull
    /// request of this thread is.
    pub(super) fn start_auto_link(self: &std::sync::Arc<Self>, request: AutoLinkRequest) {
        let entry = (request.thread.clone(), request.finished.key.clone());
        {
            let mut state = self.lock();
            if state.auto_linking.len() >= MAX_CONCURRENT
                || !state.auto_linking.insert(entry.clone())
            {
                return;
            }
        }
        let place = Place {
            inner: std::sync::Arc::clone(self),
            entry,
        };
        #[cfg(test)]
        self.auto_link_tasks.send_modify(|tasks| tasks.0 += 1);
        let inner = std::sync::Arc::clone(self);
        self.tasks.spawn(async move {
            if let Err(skip) = inner.auto_link(&request).await {
                tracing::debug!(
                    ?skip,
                    thread = request.thread,
                    "a pull request stays a candidate"
                );
            }
            #[cfg(test)]
            inner.wait_at_stage(Stage::AutoLinkHeld).await;
            drop(place);
            #[cfg(test)]
            inner.auto_link_tasks.send_modify(|tasks| tasks.1 += 1);
        });
    }

    async fn auto_link(self: &std::sync::Arc<Self>, request: &AutoLinkRequest) -> Result<(), Skip> {
        let key = &request.finished.key;
        if !self.may_launch() {
            return Err(Skip::Disabled);
        }
        if !link_source_id_is_valid(&request.run_id) || !link_source_id_is_valid(&request.call_id) {
            return Err(Skip::Unnamed);
        }
        let (storage, thread, wanted) = (self.storage.clone(), request.thread.clone(), key.clone());
        let decided = self
            .blocking(move || -> Result<bool, StorageError> {
                let state = storage.pull_request_thread_state(&thread)?;
                if state.active_links.iter().any(|link| link.key == wanted) {
                    return Ok(true);
                }
                Ok(storage
                    .pull_request_link_history(&thread, 200)?
                    .iter()
                    .any(|link| {
                        link.key == wanted
                            && link
                                .end
                                .is_some_and(|end| end.reason == LinkEndReason::Unlinked)
                    }))
            })
            .await
            .map_err(|error| Skip::Storage(error.to_string()))?
            .map_err(|error| Skip::Storage(error.to_string()))?;
        if decided {
            return Err(Skip::Decided);
        }
        let mut stopping = self.shutdown.subscribe();
        let _producer = tokio::select! {
            biased;
            _ = stopping.wait_for(|stop| *stop) => return Err(Skip::Disabled),
            permit = self.producers.enter() => permit.ok_or(Skip::Disabled)?,
        };
        if !self.may_launch() {
            return Err(Skip::Disabled);
        }
        let deadline = Duration::from_secs(self.config().fetch_timeout_seconds);
        let origin = tokio::select! {
            biased;
            _ = stopping.wait_for(|stop| *stop) => return Err(Skip::Disabled),
            origin = self.source.fetch_origin(key, deadline) => origin,
        };
        if !self.config().enabled {
            return Err(Skip::Disabled);
        }
        let origin = origin.map_err(|error| Skip::Origin(error.to_string()))?;
        self.check_origin(request, &origin)?;
        self.check_checkout(request, &origin).await?;
        self.apply(request, &origin).await
    }

    /// The checks that need nothing but GitHub's answer.
    fn check_origin(
        &self,
        request: &AutoLinkRequest,
        origin: &PullRequestOrigin,
    ) -> Result<(), Skip> {
        let finished = &request.finished;
        if origin.canonical != finished.key {
            return Err(Skip::Mismatch("another pull request"));
        }
        if origin.viewer_login.trim().is_empty()
            || origin.author_login.trim().is_empty()
            || !origin
                .viewer_login
                .eq_ignore_ascii_case(&origin.author_login)
        {
            return Err(Skip::Mismatch("not opened by this account"));
        }
        let (Some(started), Some(ended)) = (nanos(finished.call.started), nanos(finished.ended))
        else {
            return Err(Skip::Window);
        };
        let skew = i64::try_from(CREATED_AT_SKEW.as_nanos()).unwrap_or(i64::MAX);
        // GitHub's own "already exists" message names an open pull request that was created
        // earlier on purpose; it counts only when what GitHub says about it is what the message
        // said.
        let named_by_github = finished.notice.as_ref().is_some_and(|notice| {
            origin.state == PullRequestState::Open
                && origin.base_branch == notice.base
                && names_head(&notice.head, origin)
        });
        let not_before = started.saturating_sub(skew);
        let not_after = ended.saturating_add(skew);
        if (origin.created_at_ns < not_before && !named_by_github)
            || origin.created_at_ns > not_after
        {
            return Err(Skip::Window);
        }
        Ok(())
    }

    async fn check_checkout(
        self: &std::sync::Arc<Self>,
        request: &AutoLinkRequest,
        origin: &PullRequestOrigin,
    ) -> Result<(), Skip> {
        let (inner, thread) = (std::sync::Arc::clone(self), request.thread.clone());
        let (dir, head_repository, head_branch) = (
            request.finished.call.dir.clone(),
            origin.head_repository.clone(),
            origin.head_branch.clone(),
        );
        let resolution = self
            .blocking_at(Stage::AutoLinkCheckout, move || {
                if !inner.may_launch() {
                    return None;
                }
                let directories = inner.env.checkout_directories(&thread);
                Some(inner.env.resolve_call_checkout(
                    &directories,
                    Path::new(&dir),
                    head_repository.as_deref(),
                    &head_branch,
                    CHECKOUT_BUDGET,
                ))
            })
            .await
            .map_err(|error| Skip::Storage(error.to_string()))?;
        match resolution {
            None => Err(Skip::Disabled),
            Some(CheckoutResolution::Found(_)) => Ok(()),
            Some(CheckoutResolution::Missing(miss)) => Err(Skip::Checkout(format!("{miss:?}"))),
        }
    }

    /// The write: one transaction in storage, which first asks whether tracking is still on.
    async fn apply(
        self: &std::sync::Arc<Self>,
        request: &AutoLinkRequest,
        origin: &PullRequestOrigin,
    ) -> Result<(), Skip> {
        let (inner, storage, bus, thread) = (
            std::sync::Arc::clone(self),
            self.storage.clone(),
            std::sync::Arc::clone(&self.bus),
            request.thread.clone(),
        );
        let decision = AutoLinkPullRequest {
            thread_id: request.thread.clone(),
            key: origin.canonical.clone(),
            candidate_id: request.candidate.candidate_id,
            source: LinkSource {
                run_id: request.run_id.clone(),
                call_id: request.call_id.clone(),
            },
            at_ns: self.clock.now_ns(),
        };
        let outcome = self
            .write(move || -> Result<AutoLinkOutcome, StorageError> {
                let still_allowed = {
                    let inner = std::sync::Arc::clone(&inner);
                    Box::new(move || {
                        #[cfg(test)]
                        inner.run_stage_hook(Stage::AutoLinkApply);
                        inner.may_launch()
                    })
                };
                let outcome = storage.auto_link_pull_request(decision, still_allowed)?;
                if let AutoLinkOutcome::Linked { receipt, candidate } = &outcome {
                    let seq = storage
                        .next_pull_request_transition(&thread, receipt.link.link_revision)?;
                    bus.emit(Event::new(PullRequestEvent::Linked {
                        thread_id: thread.clone(),
                        link_revision: receipt.link.link_revision,
                        transition_seq: seq,
                        pull_request: Self::reference(&receipt.link.key),
                        origin: event_bus::PullRequestLinkOrigin::Automatic,
                    }));
                    Self::announce_candidate(
                        &storage,
                        &bus,
                        &thread,
                        candidate,
                        event_bus::PullRequestCandidateState::Confirmed,
                    )?;
                }
                Ok(outcome)
            })
            .await
            .map_err(|error| Skip::Storage(error.to_string()))?
            .map_err(|error| Skip::Storage(error.to_string()))?;
        match outcome {
            AutoLinkOutcome::Linked { receipt, .. } => {
                {
                    let mut state = self.lock();
                    state
                        .attribution
                        .linked(&request.thread, receipt.link.link_revision);
                    state.request_initial_link(super::flight::Target::of(&receipt.link));
                }
                self.wake.notify_one();
                Ok(())
            }
            AutoLinkOutcome::AlreadyLinked | AutoLinkOutcome::Unlinked => Err(Skip::Decided),
            AutoLinkOutcome::NotPresented => Err(Skip::Written("the candidate is not presented")),
            AutoLinkOutcome::Withdrawn => Err(Skip::Disabled),
        }
    }
}

/// Keys of the automatic links in progress (see [`MAX_CONCURRENT`]).
pub(crate) type AutoLinking = HashSet<(String, PullRequestKey)>;
