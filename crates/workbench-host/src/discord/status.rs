//! The read-only status of a project's Discord binding (issue #1413).
//!
//! Nothing here authorizes anything. [`compose`] only reads what the host already holds: the
//! configuration, the epoch ledger as it was last recorded, the registered projects, the
//! persistent reply stop and sync flag, and the last thing the connection supervisor saw
//! ([`ObservationBook`]). [`StatusHub`] keeps the composed views, numbers their changes and
//! hands the changed projects to whoever publishes them.
//!
//! - **One match rule.** A binding is shown for a project only when the canonical root of
//!   the binding is the canonical root of the project. A root that cannot be resolved or is
//!   not registered is shown for no project, and never guessed from a name or a thread.
//! - **Memory observations belong to a generation.** An observation is kept per binding name
//!   with the generation it was made under; a view uses it only for the generation that is
//!   current, and a late result of an older connection never replaces a newer one.
//! - **Raising is not waiting.** [`StatusSignal::raise`] stores a permit and returns. The
//!   signal is not the poll's wake: a reply that settles, a sync mark that clears or a
//!   connection that fails raises it without waiting for the tick, its gate or any
//!   connection's shutdown, and without starting a poll or waking an agent.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use config::{ConnectionGeneration, DiscordBinding, DiscordConfig, DiscordEpochLedger};
use storage::discord_delete::DiscordDeletePause as StoredDeletePause;
use storage::discord_notice::DiscordScanState;
use storage::discord_reply::DiscordReplyPause as StoredPause;
use storage::discord_role::DiscordRolePause as StoredRolePause;
use storage::thread_root_start::StartKind;
use storage::threads::ThreadRow;
use tokio::sync::Notify;
use workbench_protocol::ids::ProjectId;
use workbench_protocol::namespaces::settings::{
    DISCORD_POST_ID_CHOSEN, DiscordBindingStatus, DiscordBindingView, DiscordClosedReason,
    DiscordConnectionState, DiscordGuildHint, DiscordObservationFailure, DiscordPostOutcome,
    DiscordPostReply, DiscordPostView, DiscordProblem, DiscordReplyPause, DiscordReplyState,
    DiscordSourceView, DiscordUnresolvedReason, DiscordWaitDirection, DiscordWaitReason,
    DiscordWaitingView, DiscordWriteScope, DiscordWriteState, MAX_POSTS, ProjectDiscordStatus,
};
use workspace_state::{ProjectRecord, ThreadRecord};

use super::adapter::VerifyError;
use super::credential::CredentialFailure;
use super::rest::RestError;
use crate::discord_binding::{BindingRejection, canonical, resolve_all};

/// Asks the status task to compose the views again. Cloning shares the permit.
#[derive(Clone, Default)]
pub struct StatusSignal(Arc<Notify>);

impl StatusSignal {
    /// Never waits and never blocks: the permit is stored for the status task.
    pub fn raise(&self) {
        self.0.notify_one();
    }

    pub(super) async fn raised(&self) {
        self.0.notified().await;
    }
}

/// What the host last saw of one binding's connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Observation {
    generation: u64,
    verified_at_ms: Option<i64>,
    state: DiscordConnectionState,
}

/// The connection supervisor's last observation per binding name, in memory only.
#[derive(Default)]
pub(super) struct ObservationBook {
    entries: Mutex<HashMap<String, Observation>>,
}

impl ObservationBook {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Observation>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Store `next` unless a newer generation already holds the name. Whether anything changed.
    fn put(&self, name: &str, next: Observation) -> bool {
        let mut entries = self.lock();
        match entries.get(name) {
            Some(held) if held.generation > next.generation => false,
            Some(held) if *held == next => false,
            _ => {
                entries.insert(name.to_owned(), next);
                true
            }
        }
    }

    pub(super) fn connecting(&self, name: &str, generation: ConnectionGeneration) -> bool {
        self.put(
            name,
            Observation {
                generation: generation.get(),
                verified_at_ms: None,
                state: DiscordConnectionState::Connecting,
            },
        )
    }

    pub(super) fn connected(
        &self,
        name: &str,
        generation: ConnectionGeneration,
        now_ms: i64,
    ) -> bool {
        self.put(
            name,
            Observation {
                generation: generation.get(),
                verified_at_ms: Some(now_ms),
                state: DiscordConnectionState::Connected {
                    verified_at_ms: Some(now_ms),
                },
            },
        )
    }

    pub(super) fn problem(
        &self,
        name: &str,
        generation: ConnectionGeneration,
        problem: DiscordProblem,
        next_attempt_at_ms: Option<i64>,
    ) -> bool {
        let verified_at_ms = self
            .lock()
            .get(name)
            .filter(|held| held.generation == generation.get())
            .and_then(|held| held.verified_at_ms);
        let state = if problem.needs_user() {
            DiscordConnectionState::Unavailable {
                reason: problem,
                next_attempt_at_ms,
            }
        } else {
            DiscordConnectionState::Retrying {
                reason: problem,
                next_attempt_at_ms,
            }
        };
        self.put(
            name,
            Observation {
                generation: generation.get(),
                verified_at_ms,
                state,
            },
        )
    }

    /// A poll succeeded: a connection that only a poll problem marked is connected again.
    pub(super) fn poll_succeeded(&self, name: &str, generation: ConnectionGeneration) -> bool {
        let mut entries = self.lock();
        let Some(held) = entries.get_mut(name) else {
            return false;
        };
        if held.generation != generation.get()
            || matches!(held.state, DiscordConnectionState::Connected { .. })
        {
            return false;
        }
        held.state = DiscordConnectionState::Connected {
            verified_at_ms: held.verified_at_ms,
        };
        true
    }

    /// Forget what is not about a live name and generation: a removed or re-issued binding
    /// keeps no old reason. Whether anything was dropped.
    pub(super) fn retain_live(&self, live: &[(String, ConnectionGeneration)]) -> bool {
        let mut entries = self.lock();
        let before = entries.len();
        entries.retain(|name, held| {
            live.iter().any(|(live_name, generation)| {
                live_name == name && generation.get() == held.generation
            })
        });
        entries.len() != before
    }

    fn get(&self, name: &str, generation: ConnectionGeneration) -> Option<Observation> {
        self.lock()
            .get(name)
            .filter(|held| held.generation == generation.get())
            .cloned()
    }
}

pub(super) fn problem_of_credential(failure: CredentialFailure) -> DiscordProblem {
    match failure {
        CredentialFailure::NotKeyringReference => DiscordProblem::NotKeyringReference,
        CredentialFailure::Locked => DiscordProblem::CredentialLocked,
        CredentialFailure::Denied => DiscordProblem::CredentialDenied,
        CredentialFailure::Unavailable => DiscordProblem::CredentialUnavailable,
        CredentialFailure::Missing => DiscordProblem::CredentialMissing,
        CredentialFailure::Malformed => DiscordProblem::CredentialMalformed,
    }
}

pub(super) fn problem_of_rest(error: RestError) -> DiscordProblem {
    match error {
        RestError::Unauthorized => DiscordProblem::TokenRejected,
        RestError::Forbidden => DiscordProblem::PermissionDenied,
        RestError::RateLimited { .. } => DiscordProblem::RateLimited,
        RestError::CredentialLost => DiscordProblem::CredentialChanged,
        _ => DiscordProblem::Network,
    }
}

pub(super) fn problem_of_verify(error: VerifyError) -> DiscordProblem {
    match error {
        VerifyError::Rest(error) => problem_of_rest(error),
        VerifyError::BotMismatch => DiscordProblem::BotMismatch,
        VerifyError::ChannelMismatch => DiscordProblem::ChannelMismatch,
        VerifyError::MessageContentIntentMissing => DiscordProblem::MessageContentIntentMissing,
        VerifyError::HistoryPermissionMissing => DiscordProblem::HistoryPermissionMissing,
    }
}

fn unresolved(rejection: BindingRejection) -> Option<DiscordUnresolvedReason> {
    Some(match rejection {
        BindingRejection::EpochNotRecorded => DiscordUnresolvedReason::EpochNotRecorded,
        BindingRejection::ProjectAlreadyBound => DiscordUnresolvedReason::ProjectAlreadyBound,
        BindingRejection::ThreadNotFound => DiscordUnresolvedReason::ThreadNotFound,
        BindingRejection::ThreadOfAnotherProject => DiscordUnresolvedReason::ThreadOfAnotherProject,
        BindingRejection::ThreadNotDedicated => DiscordUnresolvedReason::ThreadNotDedicated,
        BindingRejection::ThreadHasWorkHistory => DiscordUnresolvedReason::ThreadHasWorkHistory,
        BindingRejection::Disabled
        | BindingRejection::RootUnavailable
        | BindingRejection::ProjectNotRegistered => return None,
    })
}

fn pause_of(stored: StoredPause) -> DiscordReplyPause {
    match stored {
        StoredPause::Unauthorized => DiscordReplyPause::Unauthorized,
        StoredPause::Forbidden => DiscordReplyPause::Forbidden,
        StoredPause::Identity => DiscordReplyPause::Identity,
        StoredPause::OutcomeUnknown => DiscordReplyPause::OutcomeUnknown,
    }
}

/// Everything [`compose`] reads. Storage and the reply services are reached through
/// closures, so the composition has no way to write.
pub(super) struct Facts<'a> {
    /// The host clock, in milliseconds: what "lately" means for a confirmed post.
    pub now_ms: i64,
    pub discord: &'a DiscordConfig,
    /// Bindings of the Phase 1 text that stay closed.
    pub closed: &'a [config::ClosedDiscordBinding],
    pub ledger: &'a DiscordEpochLedger,
    pub projects: &'a [ProjectRecord],
    pub threads: &'a [ThreadRecord],
    pub stored_thread: &'a dyn Fn(&str) -> Option<ThreadRow>,
    pub intake_run: &'a dyn Fn(&str) -> StartKind,
    /// The roots recorded for a thread, each with how it began.
    pub started: &'a dyn Fn(&str) -> Option<crate::discord_binding::StartRecords>,
    pub observations: &'a ObservationBook,
    /// Display names for the owner's screen; never read by a judgement.
    pub names: &'a super::names::NameBook,
    pub reply_pause: &'a dyn Fn(&DiscordBinding) -> Result<Option<StoredPause>, ()>,
    /// The stop of deletions of the bot in the source's parent channel.
    pub delete_pause: &'a dyn Fn(&DiscordBinding) -> Result<Option<StoredDeletePause>, ()>,
    /// The stop of role changes of the bot in the source's guild.
    pub role_pause: &'a dyn Fn(&DiscordBinding) -> Result<Option<StoredRolePause>, ()>,
    pub scan_state: &'a dyn Fn(&DiscordBinding) -> Result<Option<DiscordScanState>, ()>,
    /// Whether the reply service of this binding name and generation could not record a result.
    pub reply_faulted: &'a dyn Fn(&str, ConnectionGeneration) -> bool,
    /// The live candidates of the binding's intake and what waits, read from the ledger. `None`:
    /// the ledger could not be read, and the lists stay empty.
    pub candidates: &'a dyn Fn(
        &DiscordBinding,
    )
        -> Option<Vec<storage::discord_candidate::DiscordCandidateOverview>>,
    /// Why what waits for the lead (the second argument) is not taken.
    pub lead_wait:
        &'a dyn Fn(&DiscordBinding, &str) -> runtime::discord_candidates::DiscordLeadWait,
    /// Whether the intake is not running, so that an outcome waits for the owner to continue it.
    pub intake_stopped: &'a dyn Fn(&DiscordBinding) -> bool,
    /// The reply attempts recorded for the binding's parent channel and its threads.
    pub reply_attempts:
        &'a dyn Fn(&DiscordBinding) -> Vec<storage::discord_reply::DiscordReplyAttempt>,
    /// The messages the owner is asked about now, for the connection of this name and generation.
    pub awaiting_replies: &'a dyn Fn(&str, ConnectionGeneration) -> Vec<config::DiscordId>,
}

/// The status of every registered project.
pub(super) fn compose(facts: &Facts<'_>) -> BTreeMap<ProjectId, DiscordBindingStatus> {
    let resolutions: HashMap<String, _> = resolve_all(
        facts.discord,
        facts.ledger,
        facts.projects,
        facts.threads,
        |thread| (facts.stored_thread)(thread),
        |run| (facts.intake_run)(run),
        |thread| (facts.started)(thread),
    )
    .into_iter()
    .collect();
    let roots: Vec<(&String, &DiscordBinding, Option<std::path::PathBuf>)> = facts
        .discord
        .bindings
        .iter()
        .map(|(name, binding)| (name, binding, canonical(&binding.project_root)))
        .collect();
    let closed_roots: Vec<std::path::PathBuf> = facts
        .closed
        .iter()
        .filter_map(|closed| canonical(closed.project_root.as_deref()?))
        .collect();
    let mut statuses = BTreeMap::new();
    for project in facts.projects {
        let Ok(id) = ProjectId::new(project.id.to_string()) else {
            continue;
        };
        let root = canonical(&project.repo_root);
        let matching: Vec<_> = roots
            .iter()
            .filter(|(_, _, binding_root)| root.is_some() && *binding_root == root)
            .map(|(name, binding, _)| (name.as_str(), *binding))
            .collect();
        let status = if matching.is_empty() {
            if root
                .as_ref()
                .is_some_and(|root| closed_roots.contains(root))
            {
                DiscordBindingStatus::Closed {
                    reason: DiscordClosedReason::PhaseOneFormat,
                }
            } else {
                DiscordBindingStatus::NotConfigured
            }
        } else {
            binding_status(facts, &matching, &resolutions)
        };
        statuses.insert(id, status);
    }
    statuses
}

/// The status of the sources of one project's binding: each parent channel on its own, in the
/// order of their names.
fn binding_status(
    facts: &Facts<'_>,
    sources: &[(&str, &DiscordBinding)],
    resolutions: &HashMap<
        String,
        Result<crate::discord_binding::ResolvedBinding, BindingRejection>,
    >,
) -> DiscordBindingStatus {
    let mut views = Vec::with_capacity(sources.len());
    for (name, binding) in sources {
        match source_status(facts, name, binding, resolutions) {
            Ok(view) => views.push(view),
            Err(failure) => return DiscordBindingStatus::Unobserved { reason: failure },
        }
    }
    let Some((first, binding)) = sources.first() else {
        return DiscordBindingStatus::NotConfigured;
    };
    let (waiting, posts) = activity(facts, sources, resolutions);
    DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
        binding: config::binding_of_source(first).to_owned(),
        intake_thread: binding.intake_thread.clone(),
        lead_thread: binding.lead_thread.clone(),
        waiting,
        posts,
        sources: views,
    }))
}

/// Most candidates one status reads.
const POSTS_READ: usize = MAX_POSTS;

/// What a confirmation of a post has to match, under the assignment the screen shows now.
fn expectation<'a>(
    source: &'a DiscordBinding,
    resolved: &crate::discord_binding::ResolvedBinding,
) -> super::names::PostExpect<'a> {
    super::names::PostExpect {
        guild: source.guild_id.as_str(),
        channel: source.channel_id.as_str(),
        generation: resolved.generation.get(),
        policy: resolved.policy.get(),
    }
}

fn title_of(facts: &Facts<'_>, thread: &str) -> String {
    facts
        .threads
        .iter()
        .find(|record| record.id.to_string() == thread)
        .map_or_else(
            || "Unknown conversation".to_owned(),
            |record| {
                super::names::clean(&record.title)
                    .unwrap_or_else(|| "Unknown conversation".to_owned())
            },
        )
}

/// What waits and the posts the intake answers, for the owner's screen, from the ledger and what the
/// core last confirmed. It only reads and asks Discord nothing: a post is listed (and counted as
/// waiting) only while the connection it came through is the current one under the current policy
/// **and** the core confirmed, lately, that its author and place are visible under the owner's rules
/// (when a candidate was proposed, a reply checked or the tick looked again). What was never
/// confirmed, or not lately, or is no longer visible, is neither listed nor counted. A post the
/// intake does not answer is not listed; one waiting for its conversation is counted in `waiting`.
/// Nothing here is shown to an agent.
fn activity(
    facts: &Facts<'_>,
    sources: &[(&str, &DiscordBinding)],
    resolutions: &HashMap<
        String,
        Result<crate::discord_binding::ResolvedBinding, BindingRejection>,
    >,
) -> (Vec<DiscordWaitingView>, Vec<DiscordPostView>) {
    use runtime::discord_candidates::DiscordLeadWait;
    use storage::discord_candidate::{DiscordCandidateOutcome, DiscordCandidateState};
    use storage::discord_reply::DiscordReplyAttemptState;
    let Some((_, binding)) = sources.first() else {
        return (Vec::new(), Vec::new());
    };
    let Some(rows) = (facts.candidates)(binding) else {
        return (Vec::new(), Vec::new());
    };
    let id = |text: &str| config::DiscordId::try_from(text).ok();
    let view_of = |fact: &super::names::PostFact, source: &DiscordBinding| DiscordPostView {
        post_id: String::new(),
        author_name: fact.author_name.clone(),
        guild_name: facts.names.guild(&source.guild_id),
        channel_name: facts.names.channel(&source.channel_id),
        thread_name: fact
            .thread
            .as_deref()
            .and_then(id)
            .and_then(|thread| facts.names.thread(&thread)),
        outcome: None,
        reply: None,
    };
    // The rows of the ledger that are in the current connection's place and policy and whose post
    // is confirmed visible: the only ones counted or listed.
    let mut admitted = Vec::new();
    for row in &rows {
        let Some((name, source)) = sources.iter().find(|(_, source)| {
            source.channel_id.as_str() == row.post.channel_id
                && source.guild_id.as_str() == row.post.guild_id
        }) else {
            continue;
        };
        let Some(Ok(resolved)) = resolutions.get(*name) else {
            continue;
        };
        if resolved.generation.get() != row.post.generation
            || resolved.policy.get() != row.post.policy
        {
            continue;
        }
        let Some(fact) = facts.names.confirmed_post(
            &row.post.message_id,
            facts.now_ms,
            &expectation(source, resolved),
        ) else {
            continue;
        };
        if fact.thread != row.post.thread_id {
            continue;
        }
        admitted.push((row, *name, *source, resolved, fact));
    }
    let for_lead = admitted
        .iter()
        .filter(|(row, ..)| {
            matches!(
                row.state,
                DiscordCandidateState::Queued | DiscordCandidateState::Reserved
            )
        })
        .count();
    let for_intake = admitted
        .iter()
        .filter(|(row, ..)| row.outcome_waiting)
        .count();
    let counted = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let mut waiting = Vec::new();
    if for_lead > 0
        && let Some(lead) = binding.lead_thread.as_deref()
    {
        let reason = match (facts.lead_wait)(binding, lead) {
            DiscordLeadWait::Ready => None,
            DiscordLeadWait::WaitsForOwner => Some(DiscordWaitReason::WaitingForYou),
            DiscordLeadWait::Stopped => Some(DiscordWaitReason::ConversationStopped),
            DiscordLeadWait::Archived => Some(DiscordWaitReason::ConversationArchived),
            DiscordLeadWait::Unverified => Some(DiscordWaitReason::HistoryUnverified),
        };
        if let Some(reason) = reason {
            waiting.push(DiscordWaitingView {
                direction: DiscordWaitDirection::ToConversation,
                conversation: title_of(facts, lead),
                count: counted(for_lead),
                reason,
            });
        }
    }
    if for_intake > 0 && (facts.intake_stopped)(binding) {
        waiting.push(DiscordWaitingView {
            direction: DiscordWaitDirection::ToIntake,
            conversation: title_of(facts, &binding.intake_thread),
            count: counted(for_intake),
            reason: DiscordWaitReason::IntakeStopped,
        });
    }
    // A reply belongs to this project only through the assignment it was made under: an attempt of
    // another connection generation or policy version (the channel was given to another project,
    // or the rules changed) is not this binding's to show. Only what is shown is narrowed here: the
    // ledger that stops a message from being answered twice is read as it was.
    let attempts_of = |source: &DiscordBinding,
                       resolved: &crate::discord_binding::ResolvedBinding| {
        let mut attempts = (facts.reply_attempts)(source);
        attempts.retain(|attempt| {
            attempt.generation == resolved.generation.get()
                && attempt.policy == resolved.policy.get()
        });
        attempts
    };
    let reply_of = |name: &str,
                    source: &DiscordBinding,
                    resolved: &crate::discord_binding::ResolvedBinding,
                    message: &str| {
        let attempts = attempts_of(source, resolved);
        let of_post = |state: DiscordReplyAttemptState| {
            attempts
                .iter()
                .any(|attempt| attempt.target_message_id == message && attempt.state == state)
        };
        if (facts.awaiting_replies)(name, resolved.generation)
            .iter()
            .any(|target| target.as_str() == message)
        {
            Some(DiscordPostReply::NeedsApproval)
        } else if of_post(DiscordReplyAttemptState::Sent) {
            Some(DiscordPostReply::Sent)
        } else if of_post(DiscordReplyAttemptState::Unknown) {
            Some(DiscordPostReply::Unknown)
        } else {
            None
        }
    };
    let mut posts = Vec::new();
    let mut listed = std::collections::HashSet::new();
    for (row, name, source, resolved, fact) in &admitted {
        // The intake answers a post it has a reply to; one it has not answered is not listed.
        let Some(reply) = reply_of(name, source, resolved, &row.post.message_id) else {
            continue;
        };
        let outcome = match row.outcome {
            None => DiscordPostOutcome::Waiting,
            Some(DiscordCandidateOutcome::Accepted) => DiscordPostOutcome::InProgress,
            Some(DiscordCandidateOutcome::Declined) => DiscordPostOutcome::Declined,
            Some(DiscordCandidateOutcome::Completed) => DiscordPostOutcome::Done,
        };
        listed.insert(row.post.message_id.clone());
        // The owner's screen draws rows in a conversation for a post only when its ID says it was handed to
        // the conversation the intake hands to now: the ledger names the conversation each post went
        // to, and the binding the one it goes to now.
        let chosen = binding.lead_thread.as_deref() == Some(row.lead_thread.as_str());
        posts.push(DiscordPostView {
            post_id: if chosen {
                format!("{DISCORD_POST_ID_CHOSEN}{}", row.candidate_id)
            } else {
                format!("handed-{}", posts.len())
            },
            outcome: Some(outcome),
            reply: Some(reply),
            ..view_of(fact, source)
        });
    }
    // A post the intake answered itself, with no hand-off, from what the reply ledger and the
    // awaiting approvals say.
    for (name, source) in sources {
        let Some(Ok(resolved)) = resolutions.get(*name) else {
            continue;
        };
        let mut messages: Vec<String> = (facts.awaiting_replies)(name, resolved.generation)
            .iter()
            .map(ToString::to_string)
            .collect();
        let mut attempts = attempts_of(source, resolved);
        attempts.sort_by_key(|attempt| std::cmp::Reverse(attempt.reserved_at));
        messages.extend(
            attempts
                .iter()
                .filter(|attempt| {
                    matches!(
                        attempt.state,
                        DiscordReplyAttemptState::Sent | DiscordReplyAttemptState::Unknown
                    )
                })
                .map(|attempt| attempt.target_message_id.clone()),
        );
        for message in messages {
            if !listed.insert(message.clone()) {
                continue;
            }
            let Some(fact) =
                facts
                    .names
                    .confirmed_post(&message, facts.now_ms, &expectation(source, resolved))
            else {
                continue;
            };
            let Some(reply) = reply_of(name, source, resolved, &message) else {
                continue;
            };
            posts.push(DiscordPostView {
                post_id: format!("reply-{}", posts.len()),
                reply: Some(reply),
                ..view_of(&fact, source)
            });
        }
    }
    posts.truncate(POSTS_READ);
    (waiting, posts)
}

fn write_state<T: Copy>(
    stored: Result<Option<T>, ()>,
    reason: impl Fn(T) -> DiscordReplyPause,
) -> DiscordWriteState {
    match stored {
        Err(()) => DiscordWriteState::Unknown,
        Ok(Some(stored)) => DiscordWriteState::Paused {
            reason: reason(stored),
        },
        Ok(None) => DiscordWriteState::Ready,
    }
}

fn source_status(
    facts: &Facts<'_>,
    name: &str,
    binding: &DiscordBinding,
    resolutions: &HashMap<
        String,
        Result<crate::discord_binding::ResolvedBinding, BindingRejection>,
    >,
) -> Result<DiscordSourceView, DiscordObservationFailure> {
    let resolution = resolutions.get(name);
    let resolved = resolution.and_then(|result| result.as_ref().ok());
    let connection = match resolution {
        Some(Ok(resolved)) => facts
            .observations
            .get(name, resolved.generation)
            .map_or(DiscordConnectionState::Unknown, |held| held.state),
        Some(Err(BindingRejection::Disabled)) => DiscordConnectionState::Disabled,
        Some(Err(rejection)) => unresolved(*rejection)
            .map_or(DiscordConnectionState::Unknown, |reason| {
                DiscordConnectionState::Unresolved { reason }
            }),
        None => DiscordConnectionState::Unknown,
    };
    let replies = match (facts.reply_pause)(binding) {
        Err(()) => DiscordReplyState::Unknown,
        Ok(Some(stored)) => DiscordReplyState::Paused {
            reason: pause_of(stored),
        },
        Ok(None) if resolved.is_some_and(|r| (facts.reply_faulted)(name, r.generation)) => {
            DiscordReplyState::Paused {
                reason: DiscordReplyPause::OutcomeUnknown,
            }
        }
        Ok(None) if binding.auto_reply => DiscordReplyState::Automatic,
        Ok(None) => DiscordReplyState::Approval,
    };
    let deletes = write_state((facts.delete_pause)(binding), |stored| match stored {
        StoredDeletePause::OutcomeUnknown => DiscordReplyPause::OutcomeUnknown,
        StoredDeletePause::Unauthorized => DiscordReplyPause::Unauthorized,
        StoredDeletePause::Forbidden => DiscordReplyPause::Forbidden,
        StoredDeletePause::Identity => DiscordReplyPause::Identity,
    });
    let roles = write_state((facts.role_pause)(binding), |stored| match stored {
        StoredRolePause::OutcomeUnknown => DiscordReplyPause::OutcomeUnknown,
        StoredRolePause::Unauthorized => DiscordReplyPause::Unauthorized,
        StoredRolePause::Forbidden => DiscordReplyPause::Forbidden,
        StoredRolePause::Identity => DiscordReplyPause::Identity,
    });
    // The stored mark is only written by a poll. A connection whose verification finds the
    // history unreadable never polls, so it cannot set the mark: the observation of the
    // current connection says the same thing for as long as it holds, and the stored mark stays
    // the one source for everything else. No reply stop is made from here.
    let history_unreadable = matches!(
        connection,
        DiscordConnectionState::Retrying {
            reason: DiscordProblem::HistoryPermissionMissing,
            ..
        } | DiscordConnectionState::Unavailable {
            reason: DiscordProblem::HistoryPermissionMissing,
            ..
        }
    );
    let sync_incomplete = match resolved {
        None => false,
        Some(resolved) => match (facts.scan_state)(binding) {
            Err(()) => return Err(DiscordObservationFailure::StateUnreadable),
            Ok(state) => {
                history_unreadable
                    || state.is_some_and(|state| {
                        state.sync_incomplete
                            && state.generation == resolved.generation.get()
                            && state.destination_thread_id == binding.intake_thread
                    })
            }
        },
    };
    Ok(DiscordSourceView {
        guild_id: binding.guild_id.to_string(),
        channel_id: binding.channel_id.to_string(),
        connection,
        replies,
        deletes,
        roles,
        sync_incomplete,
        guild_name: facts.names.guild(&binding.guild_id),
        channel_name: facts.names.channel(&binding.channel_id),
    })
}

/// What a composition came to: a status for every registered project, or why it could not be
/// made.
pub(super) type Composed =
    Result<BTreeMap<ProjectId, DiscordBindingStatus>, DiscordObservationFailure>;

/// Who publishes a changed project: the project and its new revision.
pub type StatusPublisher = Arc<dyn Fn(ProjectId, u64) + Send + Sync>;

struct Entry {
    revision: u64,
    status: DiscordBindingStatus,
}

#[derive(Default)]
struct Cache {
    /// Never reused, so a revision never goes back within one core run.
    last_revision: u64,
    entries: BTreeMap<ProjectId, Entry>,
}

impl Cache {
    fn next(&mut self) -> u64 {
        self.last_revision += 1;
        self.last_revision
    }
}

/// The prepared views and their revisions.
#[derive(Default)]
pub struct StatusHub {
    signal: StatusSignal,
    cache: Mutex<Cache>,
    publisher: OnceLock<StatusPublisher>,
    /// One composition at a time, so an older one is never applied after a newer one.
    pub(super) composing: Mutex<()>,
}

impl StatusHub {
    pub fn signal(&self) -> StatusSignal {
        self.signal.clone()
    }

    /// Where changed projects go. Set once by the host composition.
    pub fn set_publisher(&self, publisher: StatusPublisher) {
        let _ = self.publisher.set(publisher);
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The prepared view of `project`, when one was composed.
    pub fn get(&self, project: &ProjectId) -> Option<ProjectDiscordStatus> {
        self.cache()
            .entries
            .get(project)
            .map(|entry| ProjectDiscordStatus {
                project: project.clone(),
                revision: entry.revision,
                binding_status: entry.status.clone(),
            })
    }

    /// Replace the views by `composed` and tell the publisher what changed.
    pub(super) fn apply(&self, composed: Composed) {
        let changed = {
            let mut cache = self.cache();
            let mut changed = Vec::new();
            match composed {
                Ok(statuses) => {
                    cache
                        .entries
                        .retain(|project, _| statuses.contains_key(project));
                    for (project, status) in statuses {
                        if cache
                            .entries
                            .get(&project)
                            .is_some_and(|held| held.status == status)
                        {
                            continue;
                        }
                        let revision = cache.next();
                        cache
                            .entries
                            .insert(project.clone(), Entry { revision, status });
                        changed.push((project, revision));
                    }
                }
                Err(reason) => {
                    let projects: Vec<ProjectId> = cache.entries.keys().cloned().collect();
                    let failed = DiscordBindingStatus::Unobserved { reason };
                    for project in projects {
                        if cache
                            .entries
                            .get(&project)
                            .is_some_and(|held| held.status == failed)
                        {
                            continue;
                        }
                        let revision = cache.next();
                        cache.entries.insert(
                            project.clone(),
                            Entry {
                                revision,
                                status: failed.clone(),
                            },
                        );
                        changed.push((project, revision));
                    }
                }
            }
            changed
        };
        if let Some(publish) = self.publisher.get() {
            for (project, revision) in changed {
                publish(project, revision);
            }
        }
    }

    /// Add the projects that have no prepared view yet, changing nothing else and publishing
    /// nothing: the query that asked for one hands it to its caller itself. When the
    /// composition failed, only `wanted` gets a view, saying so.
    pub(super) fn fill_missing(&self, composed: &Composed, wanted: &ProjectId) {
        let mut cache = self.cache();
        let statuses = match composed {
            Ok(statuses) => statuses.clone(),
            Err(reason) => BTreeMap::from([(
                wanted.clone(),
                DiscordBindingStatus::Unobserved { reason: *reason },
            )]),
        };
        for (project, status) in statuses {
            if cache.entries.contains_key(&project) {
                continue;
            }
            let revision = cache.next();
            cache.entries.insert(project, Entry { revision, status });
        }
    }
}

/// What the settings area asks for a project's status.
pub trait StatusSource: Send + Sync {
    fn status(&self, project: &ProjectId) -> ProjectDiscordStatus;

    /// The owner lifts one stop of one parent channel of the project's binding. `Err(())`: no such
    /// channel in that project's binding, or the stop could not be lifted.
    #[allow(clippy::result_unit_err)]
    fn resume_writes(
        &self,
        project: &ProjectId,
        channel: &str,
        scope: DiscordWriteScope,
    ) -> Result<bool, ()>;

    /// Whether the intake thread and the hand-off conversation a save names can be those of the
    /// project at `root`, from the stored records: the rules the intake is resolved by, and for the
    /// conversation what the delivery's gate rules out without the live registry. `hand_off` is the
    /// conversation and the intake it is judged against.
    ///
    /// # Errors
    /// The reason, as a sentence for the owner.
    fn check_threads(
        &self,
        root: &std::path::Path,
        intake: Option<&str>,
        hand_off: Option<(&str, &str)>,
    ) -> Result<(), String>;

    /// The IDs of the conversations of the project at `root` that can take a hand-off, as
    /// [`Self::check_threads`] judges them, `intake` being the thread that is not one of them.
    fn hand_off_candidates(&self, root: &std::path::Path, intake: &str) -> Vec<String>;

    /// What the owner's screen shows beside the saved guilds and channels of the project at `root`:
    /// names, whether another project's binding uses the guild, and the roles to choose from.
    /// Display only.
    fn guild_hints(&self, root: &std::path::Path) -> Vec<DiscordGuildHint>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generation(value: u64) -> ConnectionGeneration {
        ConnectionGeneration::from_u64(value)
    }

    #[test]
    fn a_late_result_of_an_older_generation_never_replaces_a_newer_one() {
        let book = ObservationBook::default();
        assert!(book.connected("main", generation(2), 10));
        assert!(!book.problem("main", generation(1), DiscordProblem::Network, None));
        assert!(matches!(
            book.get("main", generation(2)).unwrap().state,
            DiscordConnectionState::Connected { .. }
        ));
        assert!(book.get("main", generation(1)).is_none());
    }

    #[test]
    fn a_poll_problem_is_cleared_by_the_next_good_poll_and_keeps_when_it_was_verified() {
        let book = ObservationBook::default();
        book.connected("main", generation(1), 10);
        book.problem("main", generation(1), DiscordProblem::Network, None);
        assert!(matches!(
            book.get("main", generation(1)).unwrap().state,
            DiscordConnectionState::Retrying { .. }
        ));
        assert!(book.poll_succeeded("main", generation(1)));
        assert_eq!(
            book.get("main", generation(1)).unwrap().state,
            DiscordConnectionState::Connected {
                verified_at_ms: Some(10)
            }
        );
        assert!(!book.poll_succeeded("main", generation(1)));
    }

    #[test]
    fn a_removed_or_reissued_binding_keeps_no_old_reason() {
        let book = ObservationBook::default();
        book.problem("a", generation(1), DiscordProblem::CredentialLocked, None);
        book.problem("b", generation(1), DiscordProblem::CredentialLocked, None);
        assert!(book.retain_live(&[("a".into(), generation(2))]));
        assert!(book.get("a", generation(1)).is_none());
        assert!(book.get("b", generation(1)).is_none());
    }

    #[test]
    fn revisions_only_move_forward_and_an_unchanged_view_keeps_its_revision() {
        let hub = StatusHub::default();
        let project = ProjectId::new("p1").unwrap();
        let view = |state| BTreeMap::from([(project.clone(), state)]);
        hub.apply(Ok(view(DiscordBindingStatus::NotConfigured)));
        let first = hub.get(&project).unwrap().revision;
        hub.apply(Ok(view(DiscordBindingStatus::NotConfigured)));
        assert_eq!(hub.get(&project).unwrap().revision, first);
        hub.apply(Err(DiscordObservationFailure::StateUnreadable));
        let second = hub.get(&project).unwrap().revision;
        assert!(second > first);
        // A project that disappears and comes back never reuses a revision.
        hub.apply(Ok(BTreeMap::new()));
        assert!(hub.get(&project).is_none());
        hub.apply(Ok(view(DiscordBindingStatus::NotConfigured)));
        assert!(hub.get(&project).unwrap().revision > second);
    }
}
