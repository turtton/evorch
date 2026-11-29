//! What the client remembers of the branches (ADR 0045 E8) a person creates from a completed
//! turn: which one is being created, where it goes, and why the last one was refused.
//!
//! Creating a branch only reserves a thread in the core (`BranchThread`); nothing runs
//! until the first message is sent in it. The destination id is made here when the person
//! presses "ここから分岐" and is kept until the core says the thread exists, so a retry after
//! a refusal or a lost reply names the same thread and the core answers `AlreadyApplied`
//! instead of making a second one. The screens and their versions are drawn from the core's
//! own projection (`transcript::branching`), never from this state.
use std::collections::BTreeMap;

use workbench_protocol::{
    commands::{Command, ForkSeed},
    ids::{ProjectId, RunId, ThreadId},
    namespaces::ConversationCommand,
    views::RunRole,
    wire::MessageCount,
};

use super::cache::Cache;
use super::connection::{Action, NOT_SENT};
use super::features::{Navigation, lanes::LanesFeature};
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

/// What "ここから分岐" pressed on a footer asks for.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub parent: ThreadId,
    pub point: Point,
    pub reason: String,
}

#[derive(Debug, Default, Clone)]
pub struct Branching {
    /// The destination of each branch whose creation did not end in a thread: a retry of the
    /// same press names it again.
    targets: BTreeMap<(ThreadId, Point), ThreadId>,
    /// Branches whose reply is awaited, by destination. A reply that was lost stays here
    /// until the core's receipt settles it after a reconnect.
    inflight: BTreeMap<ThreadId, Attempt>,
    refused: Option<Refused>,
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
        self.refused = None;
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

    /// The core has the thread (newly made, or made by an earlier send of the same press).
    pub fn created(&mut self, target: &ThreadId) {
        let Some(attempt) = self.inflight.remove(target) else {
            return;
        };
        self.targets.remove(&(attempt.parent, attempt.point));
        self.refused = None;
        self.created = Some(Created {
            project: attempt.project,
            from: attempt.from,
            target: attempt.target,
        });
    }

    /// The core did not make the thread, or the command was not sent. What the person saw
    /// stays as it was; the destination is kept for the retry.
    pub fn failed(&mut self, target: &ThreadId, reason: impl Into<String>) {
        let Some(attempt) = self.inflight.remove(target) else {
            return;
        };
        self.refused = Some(Refused {
            parent: attempt.parent,
            point: attempt.point,
            reason: reason.into(),
        });
    }

    /// A branch created and not yet taken: shown once.
    pub fn take_created(&mut self) -> Option<Created> {
        self.created.take()
    }

    /// Whether the branch of `point` of `parent` is being created.
    pub fn creating(&self, parent: &ThreadId, point: &Point) -> bool {
        self.inflight
            .values()
            .any(|attempt| &attempt.parent == parent && &attempt.point == point)
    }

    /// Whether the last attempt was refused and the reason is shown.
    pub fn has_refusal(&self) -> bool {
        self.refused.is_some()
    }

    /// Why the last attempt at `point` of `parent` was refused, until the next press.
    pub fn refusal(&self, parent: &ThreadId, point: &Point) -> Option<&str> {
        self.refused
            .as_ref()
            .filter(|refused| &refused.parent == parent && &refused.point == point)
            .map(|refused| refused.reason.as_str())
    }

    /// The destination a press of `point` of `parent` would name now.
    #[cfg(test)]
    pub fn target_of(&self, parent: &ThreadId, point: &Point) -> Option<&ThreadId> {
        self.targets.get(&(parent.clone(), point.clone()))
    }
}

/// What the transcript needs to offer branching in the thread it draws.
#[derive(Clone, Copy)]
pub struct BranchView<'a> {
    pub project: &'a ProjectId,
    pub branching: &'a Branching,
    /// The lanes the core listed or announced: a lane's thread offers no branching.
    pub lanes: Option<&'a LanesFeature>,
}

impl BranchView<'_> {
    /// Whether `thread` is a lane's thread as far as the projection says: an attached lane
    /// names its lead in the thread's summary; a detached one has none and is told apart
    /// only by the lanes the core listed or announced. The core refuses the rest by
    /// itself (`BranchThread` of a lane's run), and the reason is shown.
    pub fn is_lane(&self, cache: &Cache, thread: &ThreadId) -> bool {
        cache
            .threads
            .get(thread.as_str())
            .is_some_and(|summary| summary.lead_thread.is_some())
            || self.lanes.is_some_and(|lanes| lanes.is_lane_thread(thread))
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
        let third = destination(&branching.begin(request("r", 2)).unwrap());
        assert_ne!(first, third);
        branching.failed(&third, "no");
        let other = destination(&branching.begin(request("r", 4)).unwrap());
        assert_ne!(third, other);
    }

    // Given: a branch being created
    // Then: a second press of the same point waits while another point is free, and a
    //       reply for another destination changes nothing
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
}
