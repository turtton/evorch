//! The host side of `github_comment`: one comment posted as the owner's account, or nothing.
//!
//! The item is looked up first, and what was judged then is carried into one permit
//! transaction of the comment ledger, run under the observation lock right after a fresh
//! observation: a revocation either commits before it and refuses the post, or after it and
//! lets at most this one out. A post counts as done only when GitHub's answer proves it; any
//! other post that started is unknown, and nothing is ever sent again by itself. No lock is
//! held while `gh` runs.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use runtime::discord_tools::CallerLive;
use runtime::github_tools::{
    GithubCaller, GithubCommentAnswer, GithubCommentRequest, GithubItemKind, GithubReadRequest,
    GithubToolAnswer, GithubToolSink,
};
use runtime::pull_requests::ReapedRun;
use secret_guard::SecretRedactor;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use storage::github_binding::GithubExpect;
use storage::github_comment::{
    CommentPermit, CommentResult, CommentTarget, GITHUB_COMMENT_MAX_PER_HOUR, PermitOutcome, Scope,
};
use storage::github_notice::{self, ViewerFence};

use super::gh::{self, GhClient, GhFailure};
use super::host::GithubHost;
use super::observe::GithubObservation;
use super::read::{Author, HourWindow, Standing, author_key, judge, key_of, standing};

macro_rules! lookup_query {
    ($item:literal) => {
        concat!(
            "query($owner:String!,$name:String!,$number:Int!){viewer{login} ",
            "repository(owner:$owner,name:$name){",
            $item,
            "(number:$number){id number url author{__typename login}}}}"
        )
    };
}

pub(super) const LOOKUP_ISSUE: &str = lookup_query!("issue");
pub(super) const LOOKUP_PULL_REQUEST: &str = lookup_query!("pullRequest");
pub(super) const LOOKUP_DISCUSSION: &str = lookup_query!("discussion");
pub(super) const ADD_COMMENT: &str = "mutation($id:ID!,$body:String!){addComment(input:{subjectId:$id,body:$body}){commentEdge{node{url}}}}";
pub(super) const ADD_DISCUSSION_COMMENT: &str = "mutation($id:ID!,$body:String!){addDiscussionComment(input:{discussionId:$id,body:$body}){comment{url}}}";

const NODE_ID_MAX: usize = 100;

/// How one kind of item is looked up, addressed and commented on.
struct Kind {
    lookup: &'static str,
    field: &'static str,
    path: &'static str,
    mutation: &'static str,
    /// Where the answer of the mutation holds the new comment.
    comment: &'static str,
}

const fn kind_of(kind: GithubItemKind) -> Kind {
    match kind {
        GithubItemKind::Issue => Kind {
            lookup: LOOKUP_ISSUE,
            field: "issue",
            path: "issues",
            mutation: ADD_COMMENT,
            comment: "/data/addComment/commentEdge/node",
        },
        GithubItemKind::PullRequest => Kind {
            lookup: LOOKUP_PULL_REQUEST,
            field: "pullRequest",
            path: "pull",
            mutation: ADD_COMMENT,
            comment: "/data/addComment/commentEdge/node",
        },
        GithubItemKind::Discussion => Kind {
            lookup: LOOKUP_DISCUSSION,
            field: "discussion",
            path: "discussions",
            mutation: ADD_DISCUSSION_COMMENT,
            comment: "/data/addDiscussionComment/comment",
        },
    }
}

const fn stored_kind(kind: GithubItemKind) -> github_notice::GithubItemKind {
    match kind {
        GithubItemKind::Issue => github_notice::GithubItemKind::Issue,
        GithubItemKind::PullRequest => github_notice::GithubItemKind::PullRequest,
        GithubItemKind::Discussion => github_notice::GithubItemKind::Discussion,
    }
}

/// The time of the ledger, in milliseconds since the epoch.
pub(crate) type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub(crate) fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_millis()).ok())
            .unwrap_or(0)
    })
}

/// What was judged before `gh` was asked about the item.
#[derive(Clone)]
struct Judged {
    binding_key: String,
    expect: GithubExpect,
    /// Who the host knows `@me` to be, when a block names it.
    known_viewer: Option<String>,
    /// Set when `@me` is listed at all.
    viewer_fence: Option<ViewerFence>,
}

/// What the lookup found.
struct Looked {
    subject_id: String,
    author: Option<String>,
    /// The account that got the answer: the one the post would go out as.
    viewer: String,
}

#[derive(Deserialize)]
struct Subject {
    id: String,
    number: u64,
    url: String,
    author: Option<Author>,
}

pub(crate) struct GithubCommentSink {
    host: Arc<GithubHost>,
    gh: GhClient,
    redactor: SecretRedactor,
    /// Lookups are bounded like reads, in a window of their own.
    lookups: HourWindow,
    clock: Clock,
    #[cfg(test)]
    pub(super) hooks: Hooks,
}

impl GithubCommentSink {
    pub(crate) fn new(host: Arc<GithubHost>, gh: GhClient, clock: Clock) -> Self {
        Self {
            host,
            gh,
            redactor: SecretRedactor::from_env(),
            lookups: HourWindow::default(),
            clock,
            #[cfg(test)]
            hooks: Hooks::default(),
        }
    }

    /// `Err` is a refusal before anything was sent.
    async fn post(
        &self,
        caller: &GithubCaller,
        request: GithubCommentRequest,
    ) -> Result<GithubCommentAnswer, GithubCommentAnswer> {
        use GithubCommentAnswer::{RateLimited, TextRejected, Unavailable};
        if self.redactor.detect(&request.body).is_some() {
            return Err(TextRejected);
        }
        let repo = format!("{}/{}", request.owner, request.name);
        let kind = kind_of(request.kind);
        let item_url = format!("https://github.com/{repo}/{}/{}", kind.path, request.number);

        let judged = {
            let (host, caller, repo) = (self.host.clone(), caller.clone(), repo.clone());
            blocking(move || first_judgment(&host, &caller, &repo)).await?
        };
        #[cfg(test)]
        pause(&self.hooks.after_obs1).await;

        if !self.lookups.count(judged.binding_key.clone()) {
            return Err(RateLimited);
        }
        let looked = self.look_up(&request, &item_url).await?;
        // Held until the POST returned, and taken before the attempt is recorded.
        let permit = self.gh.tool_permit().await.ok_or(RateLimited)?;
        if !is_live(&caller.live).await {
            return Err(Unavailable);
        }
        #[cfg(test)]
        pause(&self.hooks.before_permit).await;

        let attempt_id = format!("gcom-{}", uuid::Uuid::new_v4().simple());
        let subject_id = looked.subject_id.clone();
        self.permit(Attempt {
            attempt_id: attempt_id.clone(),
            caller: caller.clone(),
            repo: repo.clone(),
            target: CommentTarget {
                repo,
                kind: stored_kind(request.kind),
                number: request.number,
            },
            body_sha256: format!("{:x}", Sha256::digest(request.body.as_bytes())),
            judged,
            looked,
        })
        .await?;
        #[cfg(test)]
        pause(&self.hooks.after_permit).await;

        if !is_live(&caller.live).await {
            self.settle(attempt_id, CommentResult::NotSent).await;
            return Err(Unavailable);
        }
        let run = self
            .gh
            .mutate(
                permit,
                kind.mutation,
                &[("id", &subject_id), ("body", &request.body)],
                gh::COMMENT_DEADLINE,
                gh::COMMENT_STDOUT_LIMIT,
            )
            .await;
        if run == ReapedRun::Unconfirmed {
            // Left `sending`: nothing else goes out until another host finds it.
            let host = self.host.clone();
            let _ = tokio::task::spawn_blocking(move || {
                host.report("github_comment_cleanup_unconfirmed", &attempt_id);
            })
            .await;
            return Ok(GithubCommentAnswer::OutcomeUnknown);
        }
        Ok(
            match blocking(move || posted_url(&run, &kind, &item_url))
                .await
                .ok()
            {
                Some(url) => {
                    self.settle(attempt_id, CommentResult::Posted).await;
                    GithubCommentAnswer::Posted { url: Some(url) }
                }
                None => {
                    self.settle(attempt_id, CommentResult::Unknown).await;
                    GithubCommentAnswer::OutcomeUnknown
                }
            },
        )
    }

    async fn look_up(
        &self,
        request: &GithubCommentRequest,
        item_url: &str,
    ) -> Result<Looked, GithubCommentAnswer> {
        let permit = self.gh.tool_permit().await;
        let permit = permit.ok_or(GithubCommentAnswer::RateLimited)?;
        let kind = kind_of(request.kind);
        let stdout = self
            .gh
            .graphql(
                permit,
                kind.lookup,
                &[("owner", &request.owner), ("name", &request.name)],
                &[("number", u64::from(request.number))],
                gh::COMMENT_DEADLINE,
                gh::COMMENT_STDOUT_LIMIT,
            )
            .await
            .map_err(|error| match gh::gh_failure(&error) {
                GhFailure::Unavailable => GithubCommentAnswer::Unavailable,
                GhFailure::GhUnavailable => GithubCommentAnswer::GhUnavailable,
                GhFailure::RateLimited => GithubCommentAnswer::RateLimited,
            })?;
        let (number, item_url) = (request.number, item_url.to_owned());
        blocking(move || looked(&stdout, kind.field, number, &item_url)).await
    }

    /// Records the attempt as `sending`, or says why it may not be sent.
    async fn permit(&self, attempt: Attempt) -> Result<(), GithubCommentAnswer> {
        let (host, clock) = (self.host.clone(), self.clock.clone());
        #[cfg(test)]
        let (in_permit, lose_ack) = (
            take(&self.hooks.in_permit),
            self.hooks
                .lose_permit_ack
                .swap(false, std::sync::atomic::Ordering::SeqCst),
        );
        tokio::task::spawn_blocking(move || {
            let observed = host.observe_then(|observation| {
                let decision = attempt.decide(&host, observation, clock());
                #[cfg(test)]
                if let Some(hook) = in_permit {
                    hook();
                }
                #[cfg(test)]
                let decision = decision.map(|written| {
                    if lose_ack {
                        Err(storage::StorageError::WriterClosed)
                    } else {
                        written
                    }
                });
                decision
            });
            // Nothing below holds the observation lock.
            let Ok((decision, mut diagnostics)) = observed else {
                return Err(GithubCommentAnswer::Unavailable);
            };
            let refused = match decision {
                None => Some(GithubCommentAnswer::Unavailable),
                Some(Err(_)) => {
                    // The row may have been written and its acknowledgement lost.
                    let _ = host.storage.abandon_github_comment(
                        attempt.attempt_id.clone(),
                        host.core_epoch.clone(),
                        clock(),
                    );
                    diagnostics.push(("github_comment_ledger_failed", "permit".into()));
                    Some(GithubCommentAnswer::Unavailable)
                }
                Some(Ok(tx)) => {
                    diagnostics.extend(
                        tx.diagnostics
                            .iter()
                            .map(|diagnostic| (diagnostic.code, diagnostic.detail())),
                    );
                    match tx.outcome {
                        PermitOutcome::Permitted => None,
                        PermitOutcome::Busy | PermitOutcome::CapReached => {
                            Some(GithubCommentAnswer::RateLimited)
                        }
                        PermitOutcome::NotCurrent | PermitOutcome::Duplicate => {
                            Some(GithubCommentAnswer::Unavailable)
                        }
                        PermitOutcome::Damaged(scope) => {
                            diagnostics
                                .push(("github_comment_ledger_damaged", attempt.damaged(scope)));
                            Some(GithubCommentAnswer::Unavailable)
                        }
                    }
                }
            };
            host.publish(diagnostics);
            refused.map_or(Ok(()), Err)
        })
        .await
        .unwrap_or(Err(GithubCommentAnswer::Unavailable))
    }

    /// Records what came of an attempt. A failure leaves it `sending`, which keeps the slot
    /// closed until another host makes it `unknown`.
    async fn settle(&self, attempt_id: String, result: CommentResult) {
        let (host, clock) = (self.host.clone(), self.clock.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let once = || {
                host.storage.settle_github_comment(
                    attempt_id.clone(),
                    host.core_epoch.clone(),
                    result,
                    clock(),
                )
            };
            if once().is_err() && once().is_err() {
                host.report("github_comment_settle_failed", &attempt_id);
            }
        })
        .await;
    }
}

/// One post about to be permitted.
struct Attempt {
    attempt_id: String,
    caller: GithubCaller,
    repo: String,
    target: CommentTarget,
    body_sha256: String,
    judged: Judged,
    looked: Looked,
}

impl Attempt {
    /// Judges the post on `observation` and, if it still holds, asks the ledger. `None` when
    /// it does not. Runs under the observation lock.
    fn decide(
        &self,
        host: &GithubHost,
        observation: &GithubObservation,
        now_ms: i64,
    ) -> Option<Result<storage::github_comment::PermitTx, storage::StorageError>> {
        let (key, binding) = judge(observation, &self.caller, &self.repo)?;
        if expect_of(observation, key).as_ref() != Some(&self.judged.expect) {
            return None;
        }
        let hidden = |viewer: &str| {
            standing(binding, self.looked.author.as_deref(), viewer) == Standing::Hidden
        };
        // Blocked as either account the host may post as is blocked.
        if hidden(&self.looked.viewer) || self.judged.known_viewer.as_deref().is_some_and(hidden) {
            return None;
        }
        Some(host.storage.permit_github_comment(CommentPermit {
            attempt_id: self.attempt_id.clone(),
            core_epoch: host.core_epoch.clone(),
            expect: self.judged.expect.clone(),
            viewer_fence: self.judged.viewer_fence.clone(),
            target: self.target.clone(),
            body_sha256: self.body_sha256.clone(),
            cap: u32::from(observation.settings.comments_per_hour).min(GITHUB_COMMENT_MAX_PER_HOUR),
            now_ms,
        }))
    }

    /// What a damaged row stopped, without anything of the body but the start of its digest.
    fn damaged(&self, scope: Scope) -> String {
        match scope {
            Scope::Target => format!(
                "target {} {} {}",
                self.target.repo,
                self.target.kind.as_str(),
                self.target.number
            ),
            Scope::Body => format!("body {}", &self.body_sha256[..8]),
            Scope::All => "all".into(),
        }
    }
}

/// The stored state of the binding `key` as the observation committed it.
fn expect_of(observation: &GithubObservation, key: &str) -> Option<GithubExpect> {
    observation
        .rows
        .iter()
        .find(|row| row.binding_key == key)
        .map(|row| GithubExpect {
            binding_key: row.binding_key.clone(),
            generation: row.generation,
            config_revision: row.config_revision,
        })
}

fn first_judgment(host: &GithubHost, caller: &GithubCaller, repo: &str) -> Option<Judged> {
    let observation = host.observe().ok()?;
    let (key, binding) = judge(&observation, caller, repo)?;
    let expect = expect_of(&observation, key)?;
    let names_me = |entries: &[String]| entries.iter().any(|entry| entry == "@me");
    // The observation lock is released: the viewer is read alone.
    let (known_viewer, viewer_fence) = if names_me(&binding.blocked) {
        let (viewer, fence) = host.viewer_with_fence();
        (viewer, Some(fence))
    } else {
        (None, names_me(&binding.ignore).then(|| host.viewer_fence()))
    };
    Some(Judged {
        binding_key: key.to_owned(),
        expect,
        known_viewer,
        viewer_fence,
    })
}

/// The item of a lookup's answer, if the answer is about the very item that was asked for.
fn looked(stdout: &[u8], field: &str, number: u32, item_url: &str) -> Option<Looked> {
    let mut answer: Value = serde_json::from_slice(stdout).ok()?;
    if gh::carries_errors(&answer) {
        return None;
    }
    let viewer = author_key(
        None,
        answer.pointer("/data/viewer/login").and_then(Value::as_str),
    )?;
    let item = answer
        .pointer_mut(&format!("/data/repository/{field}"))?
        .take();
    let item: Subject = serde_json::from_value(item).ok()?;
    let node_id = (1..=NODE_ID_MAX).contains(&item.id.len())
        && item
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_=-".contains(&b));
    // A renamed or transferred repository, or a moved item, answers under its old name.
    (node_id && item.number == u64::from(number) && item.url.eq_ignore_ascii_case(item_url)).then(
        || Looked {
            subject_id: item.id,
            author: key_of(item.author.as_ref()),
            viewer,
        },
    )
}

/// The URL of the new comment when the run proves that it was posted: a complete successful
/// answer without errors or stderr output that names a comment of the very item.
fn posted_url(run: &ReapedRun, kind: &Kind, item_url: &str) -> Option<String> {
    let ReapedRun::Exited(output) = run else {
        return None;
    };
    if output.exit_code != Some(0) || output.stdout_truncated || !output.stderr.is_empty() {
        return None;
    }
    let answer: Value = serde_json::from_slice(&output.stdout).ok()?;
    if gh::carries_errors(&answer) {
        return None;
    }
    let url = answer.pointer(kind.comment)?.get("url")?.as_str()?;
    let (item, anchor) = url.split_at_checked(item_url.len())?;
    let id = anchor
        .strip_prefix("#issuecomment-")
        .or_else(|| anchor.strip_prefix("#discussioncomment-"))?;
    (item.eq_ignore_ascii_case(item_url)
        && (1..=20).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_digit()))
    .then(|| url.to_owned())
}

/// `work` off the async threads; anything it cannot answer is a refusal.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Result<T, GithubCommentAnswer> {
    tokio::task::spawn_blocking(work)
        .await
        .ok()
        .flatten()
        .ok_or(GithubCommentAnswer::Unavailable)
}

/// The runtime's check reads files.
async fn is_live(live: &CallerLive) -> bool {
    let live = live.clone();
    tokio::task::spawn_blocking(move || live.is_live())
        .await
        .unwrap_or(false)
}

#[async_trait::async_trait]
impl GithubToolSink for GithubCommentSink {
    async fn read(&self, _: &GithubCaller, _: GithubReadRequest) -> GithubToolAnswer {
        GithubToolAnswer::Unavailable
    }

    async fn comment(
        &self,
        caller: &GithubCaller,
        request: GithubCommentRequest,
    ) -> GithubCommentAnswer {
        self.post(caller, request)
            .await
            .unwrap_or_else(|refused| refused)
    }
}

/// Holds a comment at one point until the test lets it go on.
#[cfg(test)]
pub(super) struct Gate {
    pub(super) arrived: tokio::sync::oneshot::Sender<()>,
    pub(super) release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct Hooks {
    pub(super) after_obs1: std::sync::Mutex<Option<Gate>>,
    pub(super) before_permit: std::sync::Mutex<Option<Gate>>,
    pub(super) after_permit: std::sync::Mutex<Option<Gate>>,
    /// Runs inside the observation lock, after the permit transaction.
    pub(super) in_permit: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Makes the acknowledgement of the next permit look lost.
    pub(super) lose_permit_ack: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
fn take<T>(slot: &std::sync::Mutex<Option<T>>) -> Option<T> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

#[cfg(test)]
async fn pause(gate: &std::sync::Mutex<Option<Gate>>) {
    let gate = take(gate);
    if let Some(gate) = gate {
        let _ = gate.arrived.send(());
        let _ = gate.release.await;
    }
}

#[cfg(test)]
#[path = "comment_tests.rs"]
mod tests;
