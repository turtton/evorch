//! Naming a message of a Discord intake as work for the lead the owner chose (ADR 0049 §7.2;
//! DC-1, DC-14, DC-16): which message may be named, and whether it still may be shown.
//!
//! What the agent says is a reference it holds. The message is the one that reference opens to, in
//! the parent or in a followed thread, and it is a candidate only if Discord shows it now as a human's
//! message whose author, judged by every role they hold, is `normal` (a quiet or hidden author is
//! none), in a thread whose creator and starter are `normal` too. The proposal is stored before
//! anything is shown to the lead, one candidate per message however it is proposed, and its answer is
//! a fixed state. The ledger keeps IDs and never a word of the message (`storage::discord_candidate`).
//!
//! Nothing here is a tool, and nothing starts by itself: [`CandidateService::propose`] and
//! [`CandidateService::recheck`] are called by the host's own code, by the intake's
//! `intake_propose_work` through the host.

use std::sync::Arc;

use config::{CandidateId, CandidateStatus, CandidateWarrant, DiscordId, Visibility};
use storage::StorageHandle;
use storage::discord_candidate::{
    DiscordCandidateEnqueue, DiscordCandidateIntake, DiscordCandidatePost,
    DiscordCandidateProposal, DiscordCandidateSource,
};

use super::adapter::DiscordAdapter;
use super::host::threads::{ThreadStanding, thread_standing};
use super::names::PostFact;
use super::place::{self, AuthorStanding, Place};
use super::read;
use super::refs::IssuedRefs;
use super::reply::{BindingSource, CallLive, Clock, CurrentBinding};

/// One proposal, as the host received it. The project, the intake thread and the run are stamped by
/// the runtime, never taken from the agent's arguments.
#[derive(Clone)]
pub struct CandidateCall {
    pub message_ref: String,
    pub project_key: String,
    /// Where the intake was shown the message: the runtime checked it against the run's own
    /// history before it stamped it here.
    pub source: DiscordCandidateSource,
    pub intake_thread: String,
    pub intake_run_id: String,
    /// Asked again right before the proposal is stored: whether the run that made the call is still
    /// the current intake run of the connection.
    pub live: Option<CallLive>,
}

impl std::fmt::Debug for CandidateCall {
    // The reference is left out: it belongs in no log line.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CandidateCall")
            .field("intake_thread", &self.intake_thread)
            .finish_non_exhaustive()
    }
}

/// One request to read a candidate's message again, as the host received it. The run is stamped by
/// the runtime, never taken from the agent's arguments: only the intake run that proposed the
/// candidate and took its terminal outcome is answered.
#[derive(Clone)]
pub struct RereadCall {
    pub candidate_id: String,
    pub intake_run_id: String,
    /// Asked again right before the answer is handed over.
    pub live: Option<CallLive>,
}

/// What a proposal answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposed {
    pub status: CandidateStatus,
    /// The candidate's ID, for a message that is queued: the one it was given, or the one it already
    /// had.
    pub candidate: Option<CandidateId>,
}

impl Proposed {
    pub(super) const fn unavailable() -> Self {
        Self {
            status: CandidateStatus::Unavailable,
            candidate: None,
        }
    }
}

/// What looking at a stored candidate again came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateRecheck {
    /// The message is there, a human's, `normal` and in a place that still is the one it was named
    /// in.
    Eligible,
    /// It must not be shown, and the candidate was retired so it is not shown late: the message is
    /// gone or hidden, the author or a thread's creator or starter is quiet or blocked, the
    /// connection moved to another generation or policy, or the thread is not followed any more.
    Gone,
    /// Nothing could be established now (a failed or limited request). Nothing was changed.
    Undecided,
}

struct Inner {
    storage: StorageHandle,
    adapter: Arc<DiscordAdapter>,
    binding: Arc<dyn BindingSource>,
    clock: Arc<dyn Clock>,
    refs: Arc<IssuedRefs>,
    /// Names for the owner's screen only; see [`super::names`].
    names: std::sync::OnceLock<Arc<super::names::NameBook>>,
    /// Where a change of what the owner's screen lists is said. Set once.
    status: std::sync::OnceLock<super::status::StatusSignal>,
    /// Whose turn the next look at a post the owner's screen lacks a confirmation of is.
    turns: std::sync::Mutex<Turns>,
}

/// The groups of posts the owner's screen lacks a confirmation of, and how the looks are shared
/// between them: three to what waits for every one to the posts the intake answered, so that
/// neither can keep the other from being looked at (a waiting post that cannot be shown, a blocked
/// author, would otherwise take every look of every tick). A group with nothing to look at gives
/// its turns to the other. It lives as long as the connection, across ticks.
#[derive(Debug, Default)]
struct Turns {
    /// How many looks were shared between two groups.
    phase: usize,
    /// Where the next look in each group starts: a post that was looked at is not the next one.
    next: [usize; 2],
}

/// The group of what waits.
const WAITING: usize = 0;
/// The group of the posts the intake answered.
const LISTED: usize = 1;
/// Who the looks go to while both groups have posts to look at.
const SHARE: [usize; 4] = [WAITING, WAITING, WAITING, LISTED];

impl Turns {
    /// The group the next look goes to when `has` says which have a post to look at; the turn is
    /// used only when there was a choice.
    fn group(&mut self, has: [bool; 2]) -> Option<usize> {
        match has {
            [false, false] => None,
            [true, false] => Some(WAITING),
            [false, true] => Some(LISTED),
            [true, true] => {
                let group = SHARE[self.phase % SHARE.len()];
                self.phase = (self.phase + 1) % SHARE.len();
                Some(group)
            }
        }
    }
}

/// The candidate side of one binding.
pub struct CandidateService {
    inner: Arc<Inner>,
}

/// How one message stands now.
enum Judged {
    /// A human's message by this author, who is `normal`, in a place that is `normal`.
    Normal(DiscordId),
    /// It is not a candidate: hidden, quiet, gone, not followed, or not a human's.
    Out,
    /// Nothing could be established.
    Undecided,
}

/// Whether a candidate waits: for its conversation, or for an outcome to be shown to the intake.
pub(super) fn waits(row: &storage::discord_candidate::DiscordCandidateOverview) -> bool {
    row.outcome_waiting
        || matches!(
            row.state,
            storage::discord_candidate::DiscordCandidateState::Queued
                | storage::discord_candidate::DiscordCandidateState::Reserved
        )
}

impl CandidateService {
    pub fn new(
        storage: StorageHandle,
        adapter: Arc<DiscordAdapter>,
        binding: Arc<dyn BindingSource>,
        clock: Arc<dyn Clock>,
        refs: Arc<IssuedRefs>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                storage,
                adapter,
                binding,
                clock,
                refs,
                names: std::sync::OnceLock::new(),
                status: std::sync::OnceLock::new(),
                turns: std::sync::Mutex::default(),
            }),
        }
    }

    /// Where the display names of the authors of proposed messages are kept. Set once.
    pub fn set_names(&self, names: Arc<super::names::NameBook>) {
        let _ = self.inner.names.set(names);
    }

    /// Where the service says that what the owner's screen lists may have changed. Set once.
    pub fn set_status_signal(&self, signal: super::status::StatusSignal) {
        let _ = self.inner.status.set(signal);
    }

    /// Handle one proposal. Everything that is not a message the host can show as a candidate answers
    /// `unavailable` alike, and uses nothing.
    pub async fn propose(&self, call: CandidateCall) -> Proposed {
        let inner = &self.inner;
        let Some(current) = inner.binding.current() else {
            return Proposed::unavailable();
        };
        let CurrentBinding { binding, epochs } = &current;
        if !binding.enabled {
            return Proposed::unavailable();
        }
        let Ok(opened) = place::open(&inner.refs, &call.message_ref, binding, epochs) else {
            return Proposed::unavailable();
        };
        let Judged::Normal(author) = inner.judge(&current, &opened.place, &opened.message).await
        else {
            return Proposed::unavailable();
        };
        if call.live.as_ref().is_some_and(|live| !live()) {
            return Proposed::unavailable();
        }
        let (thread_id, subscription) = match &opened.place {
            Place::Parent => (None, 0),
            Place::Thread {
                thread,
                subscription,
            } => (Some(thread.to_string()), *subscription),
        };
        let id = CandidateId::from_entropy(*uuid::Uuid::new_v4().as_bytes());
        let proposal = DiscordCandidateProposal {
            intake: DiscordCandidateIntake {
                project_key: call.project_key,
                intake_thread: call.intake_thread,
            },
            candidate_id: id.as_str().to_owned(),
            intake_run_id: call.intake_run_id,
            post: DiscordCandidatePost {
                guild_id: binding.guild_id.to_string(),
                channel_id: binding.channel_id.to_string(),
                thread_id,
                message_id: opened.message.to_string(),
                author_id: author.to_string(),
                generation: epochs.generation.get(),
                policy: epochs.policy.get(),
                subscription,
            },
            source: call.source,
        };
        match inner
            .storage
            .enqueue_discord_candidate(proposal, inner.clock.now_ms())
        {
            Ok(DiscordCandidateEnqueue::Queued { candidate_id }) => Proposed {
                status: CandidateStatus::Queued,
                candidate: CandidateId::parse(&candidate_id),
            },
            Ok(DiscordCandidateEnqueue::Paused) => Proposed {
                status: CandidateStatus::Paused,
                candidate: None,
            },
            Ok(DiscordCandidateEnqueue::Unavailable) | Err(_) => Proposed::unavailable(),
        }
    }

    /// Read the one message of a candidate again, for the intake run that took its terminal outcome
    /// (`declined` or `completed`) and for no other: the one post and a reference that opens for a
    /// reply to it only. The message is judged afresh like any shown to the lead: the binding and
    /// its versions, the thread's subscription, the author and the thread's creator and starter
    /// all have to be `normal` now, and the author the one who wrote it. What fails that is retired
    /// (never shown late); what could not be established shows nothing and changes nothing.
    pub async fn reread(&self, call: RereadCall) -> Option<String> {
        let inner = &self.inner;
        let post = inner
            .storage
            .discord_candidate_reread_post(call.candidate_id.clone(), call.intake_run_id.clone())
            .ok()??;
        let current = inner.binding.current()?;
        let CurrentBinding { binding, epochs } = &current;
        let same_place = binding.enabled
            && binding.guild_id.as_str() == post.guild_id
            && binding.channel_id.as_str() == post.channel_id
            && epochs.generation.get() == post.generation
            && epochs.policy.get() == post.policy;
        let message = DiscordId::try_from(post.message_id.as_str()).ok()?;
        let place = match post.thread_id.as_deref().map(DiscordId::try_from) {
            None => Place::Parent,
            Some(Ok(thread)) => Place::Thread {
                thread,
                subscription: post.subscription,
            },
            Some(Err(_)) => return None,
        };
        if !same_place {
            inner.forget(&post.message_id);
            inner.retired(&call.candidate_id);
            return None;
        }
        match inner.judge(&current, &place, &message).await {
            Judged::Normal(author) if author.as_str() == post.author_id => {}
            Judged::Normal(_) | Judged::Out => {
                inner.forget(&post.message_id);
                inner.retired(&call.candidate_id);
                return None;
            }
            Judged::Undecided => return None,
        }
        let scope = match &place {
            Place::Parent => read::Scope::Parent,
            Place::Thread {
                thread,
                subscription,
            } => read::Scope::Thread {
                thread,
                subscription: Some(*subscription),
            },
        };
        let line = read::read_one(
            &inner.adapter,
            &inner.refs,
            binding,
            epochs,
            scope,
            &message,
            &CandidateWarrant {
                candidate_id: call.candidate_id.clone(),
                intake_run_id: call.intake_run_id.clone(),
            },
        )
        .await?;
        call.live.as_ref().is_none_or(|live| live()).then_some(line)
    }

    /// After a restart the core has confirmed nothing, yet the ledger still holds candidates that
    /// wait: for the owner's screen, look at those whose post has no confirmation under the current
    /// assignment, the looks shared between what waits and what was answered as [`Turns`] says, each
    /// group going on from where it left off (a post tried is not the next one, here or at the next
    /// tick), so that one that cannot be established does not keep the ones behind it from being
    /// looked at Only a post found visible is confirmed
    /// (and counted afterwards); nothing is delivered, retired or resumed here, and at most
    /// `*budget` posts are looked at, each taking one off it.
    pub async fn confirm_waiting(
        &self,
        rows: &[storage::discord_candidate::DiscordCandidateOverview],
        answered: &std::collections::HashSet<String>,
        budget: &mut usize,
    ) {
        let inner = &self.inner;
        let (Some(names), Some(current)) = (inner.names.get(), inner.binding.current()) else {
            return;
        };
        let CurrentBinding { binding, epochs } = &current;
        let (guild, channel) = (binding.guild_id.to_string(), binding.channel_id.to_string());
        let expect = super::names::PostExpect {
            guild: &guild,
            channel: &channel,
            generation: epochs.generation.get(),
            policy: epochs.policy.get(),
        };
        // What the owner's screen counts or lists: a candidate that waits (for its conversation, or
        // an outcome for the intake) first, and with what is left the posts it lists as answered
        // (a reply of the intake that is sent, unknown or awaits approval). One handed on and
        // answered by nobody, with nothing left to deliver, is neither, and is not looked at.
        let (waiting, listed): (Vec<_>, Vec<_>) = rows
            .iter()
            .filter(|row| waits(row) || answered.contains(&row.post.message_id))
            .filter(|row| {
                binding.enabled
                    && row.post.guild_id == guild
                    && row.post.channel_id == channel
                    && row.post.generation == expect.generation
                    && row.post.policy == expect.policy
            })
            .partition(|row| waits(row));
        let groups = [waiting, listed];
        let mut tried = std::collections::HashSet::new();
        let mut exhausted = [false; 2];
        while *budget > 0 {
            let row = {
                let mut turns = inner
                    .turns
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(group) = turns.group([!exhausted[WAITING], !exhausted[LISTED]]) else {
                    break;
                };
                let of = &groups[group];
                let from = turns.next[group];
                let found = (0..of.len()).map(|k| (from + k) % of.len()).find(|&at| {
                    let post = &of[at].post;
                    !tried.contains(&post.message_id)
                        && names
                            .confirmed_post(&post.message_id, inner.clock.now_ms(), &expect)
                            .is_none()
                });
                match found {
                    Some(at) => {
                        turns.next[group] = at + 1;
                        of[at]
                    }
                    None => {
                        exhausted[group] = true;
                        continue;
                    }
                }
            };
            let post = &row.post;
            tried.insert(post.message_id.clone());
            *budget -= 1;
            let message = DiscordId::try_from(post.message_id.as_str());
            let place = match post.thread_id.as_deref().map(DiscordId::try_from) {
                None => Some(Place::Parent),
                Some(Ok(thread)) => Some(Place::Thread {
                    thread,
                    subscription: post.subscription,
                }),
                Some(Err(_)) => None,
            };
            let (Ok(message), Some(place)) = (message, place) else {
                continue;
            };
            match inner.judge(&current, &place, &message).await {
                Judged::Normal(author) if author.as_str() != post.author_id => {
                    inner.forget(&post.message_id);
                }
                Judged::Normal(_) | Judged::Out | Judged::Undecided => {}
            }
        }
    }

    /// Look again, for the owner's screen, at the posts of this binding whose last confirmation
    /// that they are visible is getting old: each is judged afresh like a message about to be shown
    /// to the lead. One that is no longer `normal` is forgotten and listed no more (a candidate of
    /// it is retired when it is next about to be delivered, as always); one that could not be
    /// established is left to run out. At most `*budget` posts, and each takes one off it.
    pub async fn reconfirm_due(&self, budget: &mut usize) {
        let inner = &self.inner;
        let (Some(names), Some(current)) = (inner.names.get(), inner.binding.current()) else {
            return;
        };
        let channel = current.binding.channel_id.to_string();
        let due = names.posts_to_confirm(&channel, inner.clock.now_ms(), *budget);
        for (message, fact) in due {
            *budget = budget.saturating_sub(1);
            let id = DiscordId::try_from(message.as_str());
            let place = match fact.thread.as_deref().map(DiscordId::try_from) {
                None => Some(Place::Parent),
                Some(Ok(thread)) => Some(Place::Thread {
                    thread,
                    subscription: fact.subscription,
                }),
                Some(Err(_)) => None,
            };
            let (Ok(id), Some(place), true) = (
                id,
                place,
                fact.guild == current.binding.guild_id.to_string(),
            ) else {
                names.forget_post(&message);
                continue;
            };
            if let Judged::Out = inner.judge(&current, &place, &id).await {
                names.forget_post(&message);
            }
        }
    }

    /// Look at a stored candidate's message again, before it is shown to the lead or its outcome to
    /// the intake: the binding, its generation and policy, the thread's subscription, the message,
    /// its author and the thread's creator and starter are judged afresh. A candidate that must not
    /// be shown is retired here, so nothing a later release or return of the cause could show late.
    /// What could not be established changes nothing.
    pub async fn recheck(&self, candidate_id: &str) -> CandidateRecheck {
        let inner = &self.inner;
        let post = match inner
            .storage
            .discord_candidate_post(candidate_id.to_owned())
        {
            Ok(Some(post)) => post,
            Ok(None) => return CandidateRecheck::Gone,
            Err(_) => return inner.retired(candidate_id),
        };
        let Some(current) = inner.binding.current() else {
            return CandidateRecheck::Undecided;
        };
        let CurrentBinding { binding, epochs } = &current;
        let same_place = binding.enabled
            && binding.guild_id.as_str() == post.guild_id
            && binding.channel_id.as_str() == post.channel_id
            && epochs.generation.get() == post.generation
            && epochs.policy.get() == post.policy;
        let message = DiscordId::try_from(post.message_id.as_str());
        let thread = post.thread_id.as_deref().map(DiscordId::try_from);
        let place = match thread {
            None => Some(Place::Parent),
            Some(Ok(thread)) => Some(Place::Thread {
                thread,
                subscription: post.subscription,
            }),
            Some(Err(_)) => None,
        };
        let (true, Ok(message), Some(place)) = (same_place, message, place) else {
            inner.forget(&post.message_id);
            return inner.retired(candidate_id);
        };
        match inner.judge(&current, &place, &message).await {
            Judged::Normal(author) if author.as_str() == post.author_id => {
                CandidateRecheck::Eligible
            }
            Judged::Normal(_) | Judged::Out => {
                inner.forget(&post.message_id);
                inner.retired(candidate_id)
            }
            Judged::Undecided => CandidateRecheck::Undecided,
        }
    }
}

impl Inner {
    fn retired(&self, candidate_id: &str) -> CandidateRecheck {
        let _ = self
            .storage
            .retire_discord_candidate(candidate_id.to_owned());
        CandidateRecheck::Gone
    }

    /// [`Self::judge_afresh`], and what it found put into what the owner's screen lists: a post
    /// found `normal` is confirmed visible under the assignment that judged it; one found not
    /// shown is forgotten at once, whoever asked (a tick, a delivery's look, a second read); one
    /// that could not be established changes nothing and gets no more time.
    async fn judge(&self, current: &CurrentBinding, place: &Place, message: &DiscordId) -> Judged {
        let (judged, name) = self.judge_afresh(current, place, message).await;
        if let Some(names) = self.names.get() {
            match &judged {
                Judged::Normal(_) => {
                    let CurrentBinding { binding, epochs } = current;
                    let (thread, subscription) = match place {
                        Place::Parent => (None, 0),
                        Place::Thread {
                            thread,
                            subscription,
                        } => (Some(thread.to_string()), *subscription),
                    };
                    names.confirm_post(
                        message,
                        PostFact {
                            guild: binding.guild_id.to_string(),
                            channel: binding.channel_id.to_string(),
                            thread,
                            subscription,
                            generation: epochs.generation.get(),
                            policy: epochs.policy.get(),
                            author_name: name,
                            confirmed_ms: 0,
                        },
                        self.clock.now_ms(),
                    );
                    self.changed();
                }
                Judged::Out => {
                    names.forget_post(message.as_str());
                    self.changed();
                }
                Judged::Undecided => {}
            }
        }
        judged
    }

    fn forget(&self, message: &str) {
        if let Some(names) = self.names.get() {
            names.forget_post(message);
            self.changed();
        }
    }

    fn changed(&self) {
        if let Some(signal) = self.status.get() {
            signal.raise();
        }
    }

    /// Whether the message is, now, a human's message of an author and in a place the owner's
    /// rules show; the author's display name goes with it, for the owner's screen only.
    async fn judge_afresh(
        &self,
        current: &CurrentBinding,
        place: &Place,
        message: &DiscordId,
    ) -> (Judged, Option<String>) {
        let CurrentBinding { binding, epochs } = current;
        if let Place::Thread {
            thread,
            subscription,
        } = place
        {
            if !place::subscription_is_current(
                &self.storage,
                binding,
                epochs,
                thread,
                *subscription,
            ) {
                return (Judged::Out, None);
            }
            match thread_standing(&self.adapter, binding, thread).await {
                ThreadStanding::Shown {
                    visibility: Visibility::Normal,
                    ..
                } => {}
                ThreadStanding::Shown { .. } | ThreadStanding::Hidden | ThreadStanding::Gone => {
                    return (Judged::Out, None);
                }
                ThreadStanding::Unknown => return (Judged::Undecided, None),
            }
        }
        match place::human_author_standing(&self.adapter, binding, place, message).await {
            AuthorStanding::Shown {
                author,
                name,
                visibility: Visibility::Normal,
                ..
            } => (Judged::Normal(author), name),
            AuthorStanding::Shown {
                resolved: false, ..
            }
            | AuthorStanding::Unknown => (Judged::Undecided, None),
            AuthorStanding::Shown { .. } | AuthorStanding::Hidden => (Judged::Out, None),
        }
    }
}

#[cfg(test)]
mod turn_tests {
    use super::*;

    // Given: both groups have a post to look at and one look is left each time
    // When: the look is given out four times
    // Then: the answered posts get exactly one of them, the waiting ones the rest
    #[test]
    fn one_look_in_four_goes_to_the_answered_posts_while_both_groups_have_posts() {
        let mut turns = Turns::default();
        let given: Vec<_> = (0..4).map(|_| turns.group([true, true])).collect();
        assert_eq!(
            given,
            [Some(WAITING), Some(WAITING), Some(WAITING), Some(LISTED)]
        );
        let more: Vec<_> = (0..8).filter_map(|_| turns.group([true, true])).collect();
        assert_eq!(more.iter().filter(|g| **g == LISTED).count(), 2);
    }

    // Given: only one group has a post to look at
    // When: the looks are given out
    // Then: all go to it, and the turn that shares the looks between two does not move
    #[test]
    fn a_group_with_nothing_to_look_at_gives_all_its_looks_to_the_other() {
        let mut turns = Turns::default();
        assert_eq!(turns.group([false, true]), Some(LISTED));
        assert_eq!(turns.group([true, false]), Some(WAITING));
        assert_eq!(turns.group([false, false]), None);
        assert_eq!(turns.phase, 0);
    }
}
