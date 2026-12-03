//! What the client remembers of the branches (ADR 0045 E8) a person creates from a completed
//! turn: which one is being created, where it goes, and why the last one was refused.
//!
//! Creating a branch only reserves a thread in the core (`BranchThread`); nothing runs
//! until the first message is sent in it. The destination id is made here when the person
//! presses "Branch from here" and is kept until the core says the thread exists, so a retry after
//! a refusal or a lost reply names the same thread and the core answers `AlreadyApplied`
//! instead of making a second one. The screens and their versions are drawn from the core's
//! own projection (`transcript::branching`), never from this state.
use std::collections::BTreeMap;

use workbench_protocol::{
    commands::{Command, ForkSeed},
    ids::{ProjectId, RunId, ThreadId},
    namespaces::{
        ConversationCommand,
        workspace::{LineageType, ThreadDetail},
    },
    views::RunRole,
    wire::MessageCount,
};

use super::cache::Cache;
use super::connection::{Action, NOT_SENT};
use super::features::Navigation;
use super::shell::Effect;

/// A completed turn of a conversation, as the core names it: the run that completed it and
/// the number of messages it published.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Point {
    pub run: RunId,
    pub context_len: MessageCount,
}

impl Point {
    pub fn of(seed: &ForkSeed) -> Self {
        Self {
            run: seed.source_run_id.clone(),
            context_len: seed.context_len,
        }
    }

    pub fn seed(&self) -> ForkSeed {
        ForkSeed {
            source_run_id: self.run.clone(),
            context_len: self.context_len,
        }
    }
}

/// What "Branch from here" pressed on a footer asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRequest {
    pub project: ProjectId,
    /// The thread whose screen the footer was pressed in. A thread created while the
    /// person stays here is shown; one that moved on elsewhere is left alone.
    pub from: ThreadId,
    /// The thread that owns the run of `point`: the branch's parent.
    pub parent: ThreadId,
    pub point: Point,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Attempt {
    project: ProjectId,
    from: ThreadId,
    parent: ThreadId,
    point: Point,
    target: ThreadId,
}

/// A branch the core created, to be shown when the person is still where they pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub project: ProjectId,
    pub from: ThreadId,
    pub target: ThreadId,
}

#[derive(Debug, Default, Clone)]
pub struct Branching {
    /// The destination of each branch whose creation did not end in a thread: a retry of the
    /// same press names it again.
    targets: BTreeMap<(ThreadId, Point), ThreadId>,
    /// Branches whose reply is awaited, by destination. A reply that was lost stays here
    /// until the core's receipt settles it after a reconnect.
    inflight: BTreeMap<ThreadId, Attempt>,
    /// Branches the core accepted whose thread the projection does not show yet. The branch
    /// is shown once it does: until then the composer could not know the role the core
    /// reserved for it, and the point is still being created as far as a press goes.
    awaiting: BTreeMap<ThreadId, Attempt>,
    /// Branches whose receipt the core could not give: neither made nor refused as far as
    /// anyone can tell. They are not resent. The same press names the same destination
    /// again, and a projection that shows the thread settles them.
    unsettled: BTreeMap<ThreadId, Attempt>,
    /// Why the last attempt at each point of each parent was refused, until it is pressed again.
    refused: BTreeMap<(ThreadId, Point), String>,
    created: Option<Created>,
}

impl Branching {
    /// Starts creating the branch `request` asks for, unless that point is being created
    /// already. Returns the command to send. The id of the destination is made on the first
    /// press of a point and kept while its creation has not ended in a thread.
    pub fn begin(&mut self, request: BranchRequest) -> Option<Command> {
        if self.creating(&request.parent, &request.point) {
            return None;
        }
        let target = self
            .targets
            .entry((request.parent.clone(), request.point.clone()))
            .or_insert_with(|| ThreadId::new(uuid::Uuid::new_v4().to_string()).unwrap())
            .clone();
        let command = Command::Conversation(ConversationCommand::BranchThread {
            project: request.project.clone(),
            thread: target.clone(),
            fork_seed: request.point.seed(),
        });
        self.forget_refusal(&request.parent, &request.point);
        self.unsettled.remove(&target);
        self.inflight.insert(
            target.clone(),
            Attempt {
                project: request.project,
                from: request.from,
                parent: request.parent,
                point: request.point,
                target,
            },
        );
        Some(command)
    }

    /// Drops the refusal shown for `point` of `parent`; the reason of another point stays.
    fn forget_refusal(&mut self, parent: &ThreadId, point: &Point) {
        self.refused.remove(&(parent.clone(), point.clone()));
    }

    /// The core accepted the branch (newly made, or made by an earlier send of the same
    /// press). It is shown once the projection has the thread ([`Self::settle`]).
    pub fn created(&mut self, target: &ThreadId) {
        let Some(attempt) = self.inflight.remove(target) else {
            return;
        };
        self.forget_refusal(&attempt.parent, &attempt.point);
        self.awaiting.insert(target.clone(), attempt);
    }

    /// The core could not say whether the thread was made. Nothing is resent; the person may
    /// press again, which names the same destination, and a projection that has the thread
    /// ends the doubt.
    pub fn unsettled(&mut self, target: &ThreadId, reason: impl Into<String>) {
        let Some(attempt) = self.inflight.remove(target) else {
            return;
        };
        self.refused.insert(
            (attempt.parent.clone(), attempt.point.clone()),
            reason.into(),
        );
        self.unsettled.insert(target.clone(), attempt);
    }

    /// Ends the attempts whose thread the projection shows as the fork of their point of
    /// their parent in their project, however the reply or the receipt went. Such a thread
    /// carries the reserved role the composer needs.
    pub fn settle(&mut self, cache: &Cache) {
        let shown = |attempt: &Attempt| {
            cache
                .threads
                .get(attempt.target.as_str())
                .is_some_and(|summary| {
                    summary.project == attempt.project
                        && summary.branch_origin.as_ref().is_some_and(|origin| {
                            origin.parent_thread == attempt.parent
                                && Point::of(&origin.point) == attempt.point
                        })
                })
        };
        for map in [&mut self.inflight, &mut self.awaiting, &mut self.unsettled] {
            let done: Vec<_> = map
                .iter()
                .filter(|(_, attempt)| shown(attempt))
                .map(|(target, _)| target.clone())
                .collect();
            for target in done {
                let Some(attempt) = map.remove(&target) else {
                    continue;
                };
                self.targets
                    .remove(&(attempt.parent.clone(), attempt.point.clone()));
                self.refused
                    .remove(&(attempt.parent.clone(), attempt.point.clone()));
                self.created = Some(Created {
                    project: attempt.project,
                    from: attempt.from,
                    target: attempt.target,
                });
            }
        }
    }

    /// The core did not make the thread, or the command was not sent. What the person saw
    /// stays as it was; the destination is kept for the retry.
    pub fn failed(&mut self, target: &ThreadId, reason: impl Into<String>) {
        let Some(attempt) = self.inflight.remove(target) else {
            return;
        };
        self.refused
            .insert((attempt.parent, attempt.point), reason.into());
    }

    /// A branch created and not yet taken: shown once.
    pub fn take_created(&mut self) -> Option<Created> {
        self.created.take()
    }

    /// Whether the branch of `point` of `parent` is being created.
    pub fn creating(&self, parent: &ThreadId, point: &Point) -> bool {
        self.inflight
            .values()
            .chain(self.awaiting.values())
            .any(|attempt| &attempt.parent == parent && &attempt.point == point)
    }

    /// How many refusals are shown.
    pub fn refusals(&self) -> usize {
        self.refused.len()
    }

    /// Why the last attempt at `point` of `parent` was refused, until the next press of it.
    pub fn refusal(&self, parent: &ThreadId, point: &Point) -> Option<&str> {
        self.refused
            .get(&(parent.clone(), point.clone()))
            .map(String::as_str)
    }

    /// The destination a press of `point` of `parent` would name now.
    #[cfg(test)]
    pub fn target_of(&self, parent: &ThreadId, point: &Point) -> Option<&ThreadId> {
        self.targets.get(&(parent.clone(), point.clone()))
    }
}

/// What a view without the workspace feature knows of the threads' details.
pub static NO_DETAILS: BTreeMap<String, ThreadDetail> = BTreeMap::new();

/// What the transcript needs to offer branching in the thread it draws.
#[derive(Clone, Copy)]
pub struct BranchView<'a> {
    pub project: &'a ProjectId,
    pub branching: &'a Branching,
    /// The details of the threads the workspace read, which name a thread's lineage.
    pub details: &'a BTreeMap<String, ThreadDetail>,
}

impl BranchView<'_> {
    /// Whether `thread` is a lane's thread, attached or detached: the core marks it in the
    /// thread's summary (`ThreadSummary::lane`), so a lane opened cold, whose lead or
    /// directory entry was never read, offers no branching either.
    pub fn is_lane(&self, cache: &Cache, thread: &ThreadId) -> bool {
        cache
            .threads
            .get(thread.as_str())
            .is_some_and(|summary| summary.lane)
    }

    /// Whether `thread`, as the owner of a turn, is the original of the versions of that turn.
    /// A fork is known by its origin; any other thread must be known not to be an old rewind
    /// (a rewind replaces its source, and is never a version), which its detail says.
    pub fn is_original(&self, cache: &Cache, thread: &ThreadId) -> bool {
        let Some(summary) = cache.threads.get(thread.as_str()) else {
            return false;
        };
        summary.branch_origin.is_some()
            || self
                .details
                .get(thread.as_str())
                .is_some_and(|detail| detail.lineage != Some(LineageType::Rewind))
    }
}

/// Sends the command that creates the branch `request` asks for. Selecting the thread that
/// is made, or showing why it was not, is left to the reply (see [`Branching::created`]).
pub fn start(
    actions: &tokio::sync::mpsc::Sender<Action>,
    shared: &mut super::Shared,
    request: BranchRequest,
) {
    if !shared.connected {
        shared.status = NOT_SENT.into();
        return;
    }
    let Some(command) = shared.branching.begin(request) else {
        return;
    };
    let target = target_of_command(&command).cloned();
    if actions
        .try_send(Action::Command {
            command,
            draft: None,
        })
        .is_err()
        && let Some(target) = target
    {
        let reason = "the client queue is full or closed";
        shared.branching.failed(&target, reason);
        shared.status = reason.into();
    }
}

/// Whether `thread` is a branch that has not had its first message: it has its origin and no
/// root run of its own. The core takes only a chat message there.
pub fn is_unsent(cache: &Cache, thread: &ThreadId) -> bool {
    cache
        .threads
        .get(thread.as_str())
        .is_some_and(|summary| summary.branch_origin.is_some())
        && !cache
            .runs
            .values()
            .any(|run| &run.thread == thread && run.parent_run.is_none())
}

/// The role a thread's composer is held to before its first message: the role of the
/// conversation it was branched from, which the core reserved for it. Without a root run of
/// its own, a branch would otherwise offer a choice the core refuses.
pub fn reserved_role(cache: &Cache, thread: &ThreadId) -> Option<RunRole> {
    let origin = cache.threads.get(thread.as_str())?.branch_origin.as_ref()?;
    let role = cache.runs.get(origin.point.source_run_id.as_str())?.role;
    matches!(role, RunRole::Worker | RunRole::Orchestrator).then_some(role)
}

/// The selections the frame's effects ask for, taken out of them.
pub fn take_navigations(effects: &mut Vec<Effect>) -> Vec<Navigation> {
    let mut navigations = Vec::new();
    let mut rest = Vec::with_capacity(effects.len());
    for effect in std::mem::take(effects) {
        match effect {
            Effect::Navigate(navigation) => navigations.push(navigation),
            effect => rest.push(effect),
        }
    }
    *effects = rest;
    navigations
}

/// The destination of a `BranchThread` command, when it is one.
pub fn target_of_command(command: &Command) -> Option<&ThreadId> {
    match command {
        Command::Conversation(ConversationCommand::BranchThread { thread, .. }) => Some(thread),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(run: &str, len: u64) -> BranchRequest {
        BranchRequest {
            project: ProjectId::new("p").unwrap(),
            from: ThreadId::new("parent").unwrap(),
            parent: ThreadId::new("parent").unwrap(),
            point: Point {
                run: RunId::new(run).unwrap(),
                context_len: MessageCount(len),
            },
        }
    }

    fn destination(command: &Command) -> ThreadId {
        target_of_command(command).unwrap().clone()
    }

    /// A projection holding `target` as the fork `request` asked for.
    fn projection_of(target: &ThreadId, request: &BranchRequest) -> Cache {
        let mut cache = Cache::default();
        let summary = serde_json::from_value(serde_json::json!({
            "id": target.as_str(), "project": request.project.as_str(), "title": "t",
            "state": "idle",
            "branch_origin": {
                "parent_thread": request.parent.as_str(),
                "point": {
                    "source_run_id": request.point.run.as_str(),
                    "context_len": request.point.context_len.0.to_string(),
                },
            },
            "revision": "1", "updated_at": "1",
        }))
        .unwrap();
        cache.threads.insert(target.to_string(), summary);
        cache
    }

    // Given: a press that the core refused, and one whose reply was lost
    // When: the same point is pressed again
    // Then: it names the same destination; once the thread exists, a press of the same
    //       point makes a new one, and a press of another point never reuses it
    #[test]
    fn a_retry_names_the_same_destination_until_the_thread_exists() {
        let mut branching = Branching::default();
        let first = destination(&branching.begin(request("r", 2)).unwrap());
        branching.failed(&first, "refused");
        assert_eq!(
            branching.refusal(&request("r", 2).parent, &request("r", 2).point),
            Some("refused")
        );
        let second = destination(&branching.begin(request("r", 2)).unwrap());
        assert_eq!(first, second);
        assert!(
            branching
                .refusal(&request("r", 2).parent, &request("r", 2).point)
                .is_none()
        );
        branching.created(&second);
        branching.settle(&projection_of(&second, &request("r", 2)));
        let third = destination(&branching.begin(request("r", 2)).unwrap());
        assert_ne!(first, third);
        branching.failed(&third, "no");
        let other = destination(&branching.begin(request("r", 4)).unwrap());
        assert_ne!(third, other);
    }

    // Given: a branch being created
    // Then: a second press of the same point waits while another point is free, a reply for
    //       another destination changes nothing, and the branch is offered for showing only
    //       once the projection holds the thread, however early the reply came
    #[test]
    fn a_point_is_created_once_at_a_time() {
        let mut branching = Branching::default();
        let target = destination(&branching.begin(request("r", 2)).unwrap());
        let (parent, point) = (request("r", 2).parent, request("r", 2).point);
        assert!(branching.creating(&parent, &point));
        assert!(branching.begin(request("r", 2)).is_none());
        assert!(branching.begin(request("r", 4)).is_some());
        branching.created(&ThreadId::new("elsewhere").unwrap());
        assert!(branching.creating(&parent, &point));
        assert!(branching.take_created().is_none());
        branching.created(&target);
        assert!(
            branching.take_created().is_none(),
            "the projection lacks the thread"
        );
        assert!(branching.creating(&parent, &point));
        assert!(branching.begin(request("r", 2)).is_none());
        branching.settle(&Cache::default());
        assert!(branching.take_created().is_none());
        branching.settle(&projection_of(&target, &request("r", 2)));
        assert!(!branching.creating(&parent, &point));
        let created = branching.take_created().unwrap();
        assert_eq!(created.target, target);
        assert!(branching.take_created().is_none());
        assert!(
            branching
                .target_of(&request("r", 2).parent, &request("r", 2).point)
                .is_none()
        );
    }

    // Given: a thread of the same name that is not the fork of the pressed point
    // Then: it does not end the attempt
    #[test]
    fn only_the_fork_of_the_pressed_point_settles_an_attempt() {
        let mut branching = Branching::default();
        let target = destination(&branching.begin(request("r", 2)).unwrap());
        branching.settle(&projection_of(&target, &request("r", 4)));
        branching.settle(&projection_of(&target, &request("other", 2)));
        assert!(branching.take_created().is_none());
        let mut foreign = request("r", 2);
        foreign.project = ProjectId::new("elsewhere").unwrap();
        branching.settle(&projection_of(&target, &foreign));
        assert!(branching.take_created().is_none());
    }

    // Given: a branch whose reply was lost and whose receipt is unknown
    // Then: a projection that holds the thread settles it as created; without one, a press
    //       names the same destination again, with the reason shown meanwhile
    #[test]
    fn an_unsettled_branch_is_settled_by_the_projection_or_pressed_again() {
        let mut branching = Branching::default();
        let (parent, point) = (request("r", 2).parent, request("r", 2).point);
        let target = destination(&branching.begin(request("r", 2)).unwrap());
        branching.unsettled(&target, "Outcome unknown");
        assert!(!branching.creating(&parent, &point));
        assert_eq!(branching.refusal(&parent, &point), Some("Outcome unknown"));
        branching.settle(&Cache::default());
        assert!(branching.take_created().is_none());
        assert_eq!(branching.refusal(&parent, &point), Some("Outcome unknown"));

        let again = destination(&branching.begin(request("r", 2)).unwrap());
        assert_eq!(again, target);
        assert!(branching.refusal(&parent, &point).is_none());
        branching.unsettled(&target, "Outcome unknown");
        branching.settle(&projection_of(&target, &request("r", 2)));
        assert_eq!(branching.take_created().unwrap().target, target);
        assert!(branching.refusal(&parent, &point).is_none());
        assert!(branching.target_of(&parent, &point).is_none());
    }

    // Given: a refusal shown at one point
    // Then: a press, an acceptance or a settled thread of another point leaves it shown, and
    //       those of the same point take it away
    #[test]
    fn a_refusal_goes_only_with_the_attempt_at_its_own_point() {
        let mut branching = Branching::default();
        let (parent, point) = (request("r", 2).parent, request("r", 2).point);
        let first = destination(&branching.begin(request("r", 2)).unwrap());
        branching.failed(&first, "refused");
        let other = destination(&branching.begin(request("r", 4)).unwrap());
        assert_eq!(branching.refusal(&parent, &point), Some("refused"));
        branching.created(&other);
        branching.settle(&projection_of(&other, &request("r", 4)));
        assert!(branching.take_created().is_some());
        assert_eq!(branching.refusal(&parent, &point), Some("refused"));
        branching.begin(request("r", 2)).unwrap();
        assert!(branching.refusal(&parent, &point).is_none());
    }

    // Given: two points of one parent refused one after the other
    // Then: each keeps its own reason, and pressing one again drops only its own
    #[test]
    fn each_point_keeps_the_reason_it_was_refused_for() {
        let mut branching = Branching::default();
        let (parent, first, second) = (
            request("r", 2).parent,
            request("r", 2).point,
            request("r", 4).point,
        );
        let a = destination(&branching.begin(request("r", 2)).unwrap());
        branching.failed(&a, "no first");
        let b = destination(&branching.begin(request("r", 4)).unwrap());
        branching.failed(&b, "no second");
        assert_eq!(branching.refusal(&parent, &first), Some("no first"));
        assert_eq!(branching.refusal(&parent, &second), Some("no second"));
        assert_eq!(branching.refusals(), 2);
        branching.begin(request("r", 4)).unwrap();
        assert_eq!(branching.refusal(&parent, &first), Some("no first"));
        assert!(branching.refusal(&parent, &second).is_none());
    }
}
