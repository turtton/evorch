//! O-G: the GUI side of the agent browser observation, composed inside
//! BrowserFeature (not another feature or connection). Read-only: it lists the
//! runs of the selected thread, watches one of them at a time and shows its tabs,
//! its latest frame and its activity. Nothing here drives the page.
//!
//! * One run is observed at a time. Its frames come through one shared data slot
//!   (`DataSource::AgentFrames`); a payload is converted and uploaded once and
//!   never kept as bytes.
//! * What stopped is kept as a still picture, at most
//!   [`MAX_STOPPED_IMAGES`] per thread. Disconnect, a change of the selection and
//!   a revoked incarnation drop them all (or the run's own).
//! * Hidden, collapsed or minimized: the subscription is released (data cancel
//!   and unsubscribe). Showing it again asks again; no token or bind is replayed.
//! * Every request tag and data tag of this leaf has the high bit set (`TAG_BASE`),
//!   which keeps them apart from the preview's.
//! * What a core refusal or a stream failure ended is not started again by
//!   itself; the user's Retry observation does it.
//! * The list of runs is read again by itself every [`RELIST_PERIOD`] while the
//!   area is shown and connected. That read changes nothing on screen until its
//!   answer, and a failed one stops the period until Retry list.
//! * A pane of the Subagents tab may choose a run of another thread (a lane's). That
//!   run is watched through the same one watch (`live`): its thread's list is read once
//!   when it is chosen (see [`Cross`]), never on a period and never for any other lane.
//!   The selected thread's own list and its period are not touched by it, and what that
//!   list does not name is not the cross watch's to verify or end.
mod band;
mod pixels;
mod view;

pub use band::{Availability, LanePage, PaneView};

#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};
use web_time::Instant;

use workbench_protocol::{
    commands::{Command, CommandResult},
    events::UiEvent,
    ids::{ProjectId, ThreadId},
    namespaces::browser::{
        BrowserCommand, BrowserEvent, BrowserQuery, BrowserReply, BrowserResult,
        observation::{
            MAX_RUNS, MAX_STOPPED_IMAGES, ObservationId, ObservationReply, ObservationResult,
            ObservationScope, ObservationSnapshot, ObservationState, ObservationTarget,
        },
    },
    queries::{Query, QueryReply},
};

use super::{
    super::{
        Feature, FeatureContext, FeatureId, FeatureReply, Navigation, Visibility,
        data::{DataNotice, DataPayload, DataSource},
    },
    clock::Clock,
    frame::Picture,
};

pub const TAG_BASE: u64 = 1 << 63;
pub fn owns_tag(tag: u64) -> bool {
    tag >= TAG_BASE
}

/// Unsubscribes waiting to be sent; a dropped one is released by the core's own
/// bind window.
const MAX_UNSUBSCRIBES: usize = 8;
/// Scopes waiting to be checked against the core, at most one per picture kept
/// and the live one.
const MAX_VERIFY: usize = MAX_STOPPED_IMAGES + 1;

const NOTE_STOPPED: &str = "The page was closed.";
const NOTE_UNAVAILABLE: &str = "This run's browser cannot be observed";
const NOTE_REVOKED: &str = "Observation ended because the run was revoked";
const NOTE_CAPACITY: &str = "Too many pages are being observed at once. Try again in a moment.";

/// How long after a list of runs was answered the next one is asked for.
pub(super) const RELIST_PERIOD: Duration = Duration::from_secs(30);
const NOTE_ENDED: &str = "The stream ended";
const NOTE_UNEXPECTED: &str = "Unexpected reply from the core";

fn state_note(state: ObservationState) -> &'static str {
    match state {
        ObservationState::Stopped => NOTE_STOPPED,
        ObservationState::Revoked => NOTE_REVOKED,
        ObservationState::Capacity => NOTE_CAPACITY,
        ObservationState::Unavailable => NOTE_UNAVAILABLE,
        ObservationState::Starting | ObservationState::Live => NOTE_UNEXPECTED,
    }
}

/// What a request in flight is for.
#[derive(Debug)]
enum Request {
    List {
        project: ProjectId,
        thread: ThreadId,
        /// Asked on the period: what is on screen stays until the answer.
        background: bool,
    },
    /// The runs of the thread of a lane's run a pane chose, read once for that choice.
    CrossList(ObservationTarget),
    Snapshot(ObservationScope),
    /// Whether the scope is still valid, asked when no snapshot of it is.
    Verify(ObservationScope),
    Subscribe(ObservationScope),
    Token {
        scope: ObservationScope,
        subscription: ObservationId,
    },
    Unsubscribe,
}

enum Runs {
    Unknown,
    Loading,
    Loaded(Vec<ObservationScope>),
    Failed(String),
}

/// What the core said of the page of the run a pane chose from another thread. It is
/// the answer for that one run only, and it is read again only when the person chooses
/// the run again or shows its pane again.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cross {
    /// Not asked yet (or to be asked again).
    Unknown,
    Loading,
    /// The core lists the run's page.
    Found(ObservationScope),
    /// The core answered, and the run has no page.
    Absent,
    /// The core could not say.
    Failed(String),
}

/// Where the subscription of the live run stands.
#[derive(Debug, Clone)]
enum Stage {
    /// The subscribe command is in flight.
    Subscribing(u64),
    /// Subscribed: the private token is to be asked for.
    NeedToken(ObservationId),
    Token(ObservationId),
    NeedBind {
        subscription: ObservationId,
        token: ObservationId,
    },
    Binding {
        data: u64,
        subscription: ObservationId,
    },
    Streaming {
        data: u64,
        subscription: ObservationId,
    },
}

impl Stage {
    fn subscription(&self) -> Option<&ObservationId> {
        match self {
            Self::Subscribing(_) => None,
            Self::NeedToken(s) | Self::Token(s) => Some(s),
            Self::NeedBind { subscription, .. }
            | Self::Binding { subscription, .. }
            | Self::Streaming { subscription, .. } => Some(subscription),
        }
    }

    fn data(&self) -> Option<u64> {
        match self {
            Self::Binding { data, .. } | Self::Streaming { data, .. } => Some(*data),
            _ => None,
        }
    }
}

/// The picture on screen: the only copy of the pixels the GUI keeps.
struct Shown {
    picture: Picture,
    tab: ObservationId,
    /// When the frame on screen was taken in (by this feature's clock), for the "seconds
    /// ago" a still picture carries.
    at: Instant,
}

struct Live {
    scope: ObservationScope,
    stage: Stage,
    snapshot: Option<ObservationSnapshot>,
    snapshot_in_flight: bool,
    /// The snapshot should be read again (a change was signalled).
    stale: bool,
    shown: Option<Shown>,
}

/// A run that is no longer watched, with the last of what it showed.
struct Stopped {
    scope: ObservationScope,
    snapshot: Option<ObservationSnapshot>,
    shown: Shown,
    note: Option<String>,
}

/// Why the observation of a target is not started again by itself.
struct Hold {
    target: ObservationTarget,
    message: String,
}

pub struct ObservationFeature {
    next_tag: u64,
    /// The run the user wants to see. It is an intent, not a grant: the core's
    /// list decides whether it can be watched.
    target: Option<ObservationTarget>,
    /// The target was chosen in a pane for a run of another thread than the one the tab is
    /// on. It is watched where it is: the selection is not moved to its thread.
    target_cross: bool,
    cross: Cross,
    /// The thread the tab was last on.
    lead: Option<ThreadId>,
    /// Navigation to the target's thread was asked for.
    navigated: bool,
    runs: Runs,
    relist: bool,
    /// Why the periodic list failed. The runs it found before stay on screen.
    list_error: Option<String>,
    /// When the list of runs is next asked for by itself.
    list_next: Option<Instant>,
    clock: Clock,
    live: Option<Live>,
    stopped: VecDeque<Stopped>,
    hold: Option<Hold>,
    requests: HashMap<u64, Request>,
    /// Data slots to give back.
    cancels: Vec<u64>,
    outbox: VecDeque<ObservationId>,
    /// Scopes (exact, generations included) to be confirmed by the core. Apart
    /// from the live watch: a scope leaves only with the core's answer about it,
    /// or when the whole session or selection is dropped.
    verify: VecDeque<ObservationScope>,
    /// What the Subagents tab's panes asked for since the last maintain.
    band: band::Demand,
    was_discovering: bool,
    was_watching: bool,
}

impl Default for ObservationFeature {
    fn default() -> Self {
        Self::with_clock(Clock::system())
    }
}

impl ObservationFeature {
    pub(super) fn with_clock(clock: Clock) -> Self {
        Self {
            next_tag: TAG_BASE,
            target: None,
            target_cross: false,
            cross: Cross::Unknown,
            lead: None,
            navigated: false,
            runs: Runs::Unknown,
            relist: false,
            list_error: None,
            list_next: None,
            clock,
            live: None,
            stopped: VecDeque::new(),
            hold: None,
            requests: HashMap::new(),
            cancels: Vec::new(),
            outbox: VecDeque::new(),
            verify: VecDeque::new(),
            band: band::Demand::default(),
            was_discovering: false,
            was_watching: false,
        }
    }
}

impl ObservationFeature {
    /// The typed View-to-run intent. It does no I/O: the next composition pass does.
    pub fn observe_run(&mut self, target: ObservationTarget) {
        self.choose(target, false);
    }

    /// How long until the list of runs is asked for again, so that a screen at rest wakes
    /// for it. Nothing while a list is out, after a failure, or once it is due (the next
    /// pass asks for it).
    pub(super) fn relist_in(&self, now: Instant) -> Option<Duration> {
        let waiting = matches!(self.runs, Runs::Loaded(_))
            && !self.relist
            && self.list_error.is_none()
            && !self
                .requests
                .values()
                .any(|r| matches!(r, Request::List { .. }));
        self.list_next
            .filter(|_| waiting)
            .and_then(|next| next.checked_duration_since(now))
            .filter(|wait| !wait.is_zero())
    }

    fn tag(&mut self) -> u64 {
        let tag = self.next_tag;
        self.next_tag = if tag == u64::MAX { TAG_BASE } else { tag + 1 };
        tag
    }

    /// `cross`: the run is of another thread than the tab's and is watched there, without
    /// the selection following it and without the selected thread's list being read for it.
    fn choose(&mut self, target: ObservationTarget, cross: bool) {
        self.hold = None;
        self.navigated = false;
        if self
            .live
            .as_ref()
            .is_some_and(|live| live.scope.run != target.run)
        {
            self.end_live(None);
        }
        self.reset_cross();
        self.target_cross = cross;
        let known = cross
            || matches!(&self.runs, Runs::Loaded(scopes) if scopes.iter().any(|s| s.run == target.run));
        if !known {
            self.relist = true;
        }
        self.target = Some(target);
    }

    /// What was read of a lane run's thread is forgotten, and an answer still to come for it
    /// is not taken.
    fn reset_cross(&mut self) {
        self.cross = Cross::Unknown;
        self.requests
            .retain(|_, r| !matches!(r, Request::CrossList(_)));
    }

    /// The target is a run of another thread than `thread` that a pane chose.
    fn is_cross(&self, thread: &ThreadId) -> bool {
        self.target_cross
            && self
                .target
                .as_ref()
                .is_some_and(|target| target.thread != *thread)
    }

    /// The scope to subscribe to for the target, if the core has named one.
    fn candidate(&self, cross: bool) -> Option<ObservationScope> {
        let target = self.target.as_ref()?;
        if cross {
            return match &self.cross {
                Cross::Found(scope) => Some(scope.clone()),
                _ => None,
            };
        }
        if self.relist {
            return None;
        }
        let Runs::Loaded(scopes) = &self.runs else {
            return None;
        };
        scopes
            .iter()
            .find(|s| {
                s.run == target.run && s.project == target.project && s.thread == target.thread
            })
            .cloned()
    }

    /// What the session held is gone with the session (or is to be released): only
    /// the user's intent stays.
    fn forget_session(&mut self) {
        self.runs = Runs::Unknown;
        self.relist = false;
        self.list_error = None;
        self.list_next = None;
        self.live = None;
        self.stopped.clear();
        self.hold = None;
        self.requests.clear();
        self.cancels.clear();
        self.outbox.clear();
        self.verify.clear();
        self.cross = Cross::Unknown;
        self.navigated = false;
    }

    fn release_stage(&mut self, stage: &Stage) {
        if let Some(data) = stage.data() {
            self.cancels.push(data);
        }
        if let Some(subscription) = stage.subscription()
            && self.outbox.len() < MAX_UNSUBSCRIBES
        {
            self.outbox.push_back(subscription.clone());
        }
    }

    /// A `Revoked` notice ends one subscription, not necessarily a scope (a
    /// disconnect or an expired bind ends a subscription too). So whatever is
    /// on screen is put to the core, and an answer that does not confirm a
    /// scope counts as lost. A scope that cannot be queued at all is dropped.
    fn queue_verify(&mut self, scope: &ObservationScope) {
        if self.verify.contains(scope) {
            return;
        }
        if self.verify.len() < MAX_VERIFY {
            self.verify.push_back(scope.clone());
        } else {
            self.drop_scope(scope);
        }
    }

    /// The core's answer about a pending scope: it leaves the queue, and what
    /// the answer does not confirm is dropped. `true` if it was dropped.
    fn settle(&mut self, scope: &ObservationScope, reply: &FeatureReply) -> bool {
        let Some(at) = self.verify.iter().position(|s| s == scope) else {
            return false;
        };
        self.verify.remove(at);
        if Self::confirms(reply, scope) {
            return false;
        }
        self.revoke_scope(scope);
        true
    }

    /// Put every pending scope to the core, unless a snapshot of it is already
    /// asked: that answer serves the confirmation too. The live scope is asked
    /// as its own snapshot.
    fn dispatch_verify(&mut self, ctx: &mut FeatureContext<'_>) {
        let pending: Vec<_> = self.verify.iter().cloned().collect();
        for scope in pending {
            let asked = self
                .requests
                .values()
                .any(|r| matches!(r, Request::Snapshot(s) | Request::Verify(s) if *s == scope));
            if asked {
                continue;
            }
            let tag = self.tag();
            match &mut self.live {
                Some(live) if live.scope == scope => {
                    live.snapshot_in_flight = true;
                    live.stale = false;
                    self.requests.insert(tag, Request::Snapshot(scope.clone()));
                }
                _ => {
                    self.requests.insert(tag, Request::Verify(scope.clone()));
                }
            }
            ctx.query(
                tag,
                Query::Browser(BrowserQuery::GetAgentObservation { scope }),
            );
        }
    }

    /// Something suggests a revocation (a notice, a refusal, a failed or
    /// unexpected answer): everything on screen is put to the core, the pictures
    /// kept and the live scope, whichever scope the sign came from. This is the
    /// one entry to the queue; every place that sees such a sign calls it.
    fn suspect(&mut self) {
        let scopes: Vec<_> = self
            .stopped
            .iter()
            .map(|s| s.scope.clone())
            .chain(self.live.as_ref().map(|l| l.scope.clone()))
            .collect();
        self.suspect_scopes(&scopes);
    }

    /// A sign about one thread's pages (its list failed, or one of its scopes was refused or
    /// revoked) puts that thread's pages to the core, not a page of another thread that a pane
    /// watches.
    fn suspect_in(&mut self, project: &ProjectId, thread: &ThreadId) {
        let scopes: Vec<_> = self
            .stopped
            .iter()
            .map(|s| s.scope.clone())
            .chain(self.live.as_ref().map(|l| l.scope.clone()))
            .filter(|scope| &scope.project == project && &scope.thread == thread)
            .collect();
        self.suspect_scopes(&scopes);
    }

    /// The same entry for scopes a sign names in particular, such as the ones
    /// a fresh run list does not show as current.
    fn suspect_scopes(&mut self, scopes: &[ObservationScope]) {
        for scope in scopes {
            self.queue_verify(scope);
        }
    }

    /// `scope` cannot be queued or was refused: its pictures go, those of any
    /// other scope (a newer page generation or incarnation of the run) stay.
    fn drop_scope(&mut self, scope: &ObservationScope) {
        if self.live.as_ref().is_some_and(|l| l.scope == *scope) {
            self.revoke_live();
        }
        self.stopped.retain(|s| s.scope != *scope);
        let superseded = matches!(&self.runs, Runs::Loaded(scopes)
            if scopes.iter().any(|s| s.run == scope.run && s != scope));
        if self.live.is_none()
            && !superseded
            && self.target.as_ref().is_some_and(|t| t.run == scope.run)
        {
            self.hold_for(scope, NOTE_REVOKED.to_owned());
        }
    }

    /// `scope` is no longer valid, whichever state its watch is in.
    fn revoke_scope(&mut self, scope: &ObservationScope) {
        self.drop_scope(scope);
        self.unlist(scope);
        self.suspect_in(&scope.project, &scope.thread);
    }

    /// The core said `scope` is revoked: the list read earlier no longer offers that page, so
    /// the panes stop offering it before the next list. A page that only stopped being watched
    /// stays listed, and a new page of the run comes with the next list.
    fn unlist(&mut self, scope: &ObservationScope) {
        if let Runs::Loaded(scopes) = &mut self.runs {
            scopes.retain(|listed| listed != scope);
        }
        if self.cross == Cross::Found(scope.clone()) {
            self.cross = Cross::Unknown;
        }
    }

    fn push_stopped(&mut self, stopped: Stopped) {
        self.stopped.retain(|s| s.scope.run != stopped.scope.run);
        self.stopped.push_back(stopped);
        while self.stopped.len() > MAX_STOPPED_IMAGES {
            self.stopped.pop_front();
        }
    }

    /// The run stops being watched; its last picture stays as a still one.
    fn end_live(&mut self, note: Option<String>) {
        let Some(live) = self.live.take() else { return };
        self.release_stage(&live.stage);
        if let Some(shown) = live.shown {
            self.push_stopped(Stopped {
                scope: live.scope,
                snapshot: live.snapshot,
                shown,
                note,
            });
        }
    }

    fn hold_for(&mut self, scope: &ObservationScope, message: String) {
        self.hold = Some(Hold {
            target: ObservationTarget {
                project: scope.project.clone(),
                thread: scope.thread.clone(),
                run: scope.run.clone(),
            },
            message,
        });
    }

    /// The watch ended and is not started again before the user asks.
    fn finish(&mut self, message: &str) {
        let Some(scope) = self.live.as_ref().map(|l| l.scope.clone()) else {
            return;
        };
        self.end_live(Some(message.to_owned()));
        self.hold_for(&scope, message.to_owned());
    }

    /// The incarnation is no longer valid: nothing of the run stays on screen.
    fn revoke(&mut self) {
        let scope = self.live.as_ref().map(|l| l.scope.clone());
        self.revoke_live();
        if let Some(scope) = scope {
            self.suspect_in(&scope.project, &scope.thread);
        }
    }

    fn revoke_live(&mut self) {
        let Some(scope) = self.live.as_ref().map(|l| l.scope.clone()) else {
            return;
        };
        if let Some(live) = self.live.take() {
            self.release_stage(&live.stage);
        }
        self.stopped.retain(|s| s.scope != scope);
        self.unlist(&scope);
        self.hold_for(&scope, NOTE_REVOKED.to_owned());
    }

    fn apply_state(&mut self, state: ObservationState) {
        match state {
            ObservationState::Starting | ObservationState::Live => {}
            ObservationState::Revoked => self.revoke(),
            other => self.finish(state_note(other)),
        }
    }

    fn on_runs(&mut self, project: &ProjectId, thread: &ThreadId, scopes: Vec<ObservationScope>) {
        let scopes: Vec<_> = scopes
            .into_iter()
            .filter(|s| &s.project == project && &s.thread == thread)
            .take(MAX_RUNS)
            .collect();
        if let Some(live) = &self.live
            && let Some(now) = scopes.iter().find(|s| s.run == live.scope.run)
            && *now != live.scope
        {
            if now.incarnation != live.scope.incarnation {
                self.revoke();
            } else {
                self.end_live(None);
            }
        }
        self.stopped.retain(|st| {
            scopes
                .iter()
                .find(|s| s.run == st.scope.run)
                .is_none_or(|s| s.incarnation == st.scope.incarnation)
        });
        // The list shows current pages only. What is kept and not shown there as
        // it is (the run gone, or under another generation) is put to the core,
        // which answers whether it only stopped or was lost.
        // Only what belongs to the thread that was listed: a lane's page that a pane watches
        // is not in this list, and its absence says nothing of it.
        let unconfirmed: Vec<_> = self
            .stopped
            .iter()
            .map(|s| s.scope.clone())
            .chain(self.live.as_ref().map(|l| l.scope.clone()))
            .filter(|scope| {
                &scope.project == project && &scope.thread == thread && !scopes.contains(scope)
            })
            .collect();
        self.suspect_scopes(&unconfirmed);
        self.runs = Runs::Loaded(scopes);
    }

    fn on_cross_list(&mut self, target: &ObservationTarget, reply: FeatureReply) {
        if self.cross != Cross::Loading || self.target.as_ref() != Some(target) {
            return;
        }
        self.cross = match reply {
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::Runs { scopes },
            )))) => scopes
                .into_iter()
                .find(|s| {
                    s.run == target.run && s.project == target.project && s.thread == target.thread
                })
                .map_or(Cross::Absent, Cross::Found),
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::State(state),
            )))) => Cross::Failed(state_note(state).to_owned()),
            FeatureReply::Query(Err(e)) | FeatureReply::Command(Err(e)) => Cross::Failed(e.message),
            _ => Cross::Failed(NOTE_UNEXPECTED.to_owned()),
        };
    }

    fn on_subscribe_reply(&mut self, scope: ObservationScope, reply: FeatureReply, tag: u64) {
        let waiting = self.live.as_ref().is_some_and(|l| {
            l.scope == scope && matches!(l.stage, Stage::Subscribing(t) if t == tag)
        });
        let result = match reply {
            FeatureReply::Command(Ok(reply)) => match reply.result.map(|r| *r) {
                Some(CommandResult::Browser(BrowserResult::AgentObservation(r))) => Ok(r),
                _ => Err(NOTE_UNEXPECTED.to_owned()),
            },
            FeatureReply::Command(Err(e)) | FeatureReply::Query(Err(e)) => {
                Err(if e.outcome_unknown {
                    format!("{} (outcome unknown; not sent again)", e.message)
                } else {
                    e.message
                })
            }
            FeatureReply::Query(Ok(_)) => Err(NOTE_UNEXPECTED.to_owned()),
        };
        if !matches!(result, Ok(ObservationResult::Subscribed { .. })) {
            self.suspect_in(&scope.project, &scope.thread);
        }
        match result {
            Ok(ObservationResult::Subscribed { subscription, .. }) => {
                if waiting && let Some(live) = &mut self.live {
                    live.stage = Stage::NeedToken(subscription);
                } else if self.outbox.len() < MAX_UNSUBSCRIBES {
                    // Nobody wants it any more.
                    self.outbox.push_back(subscription);
                }
            }
            Ok(ObservationResult::State(state)) if waiting => match state {
                ObservationState::Starting | ObservationState::Live => self.finish(NOTE_UNEXPECTED),
                other => self.apply_state(other),
            },
            Ok(_) if waiting => self.finish(NOTE_UNEXPECTED),
            Err(message) if waiting => self.finish(&message),
            _ => {}
        }
    }

    fn on_token_reply(
        &mut self,
        scope: ObservationScope,
        subscription: ObservationId,
        reply: FeatureReply,
    ) {
        let issued = matches!(
            &reply,
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::Subscription { subscription: id, scope: s, token: Some(_), .. }
            )))) if *id == subscription && *s == scope
        );
        if !issued {
            self.suspect_in(&scope.project, &scope.thread);
        }
        let waiting = self.live.as_ref().is_some_and(|l| {
            l.scope == scope && matches!(&l.stage, Stage::Token(s) if *s == subscription)
        });
        if !waiting {
            if self.outbox.len() < MAX_UNSUBSCRIBES {
                self.outbox.push_back(subscription);
            }
            return;
        }
        match reply {
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::Subscription {
                    subscription: id,
                    scope: s,
                    token: Some(token),
                    ..
                },
            )))) if id == subscription && s == scope => {
                if let Some(live) = &mut self.live {
                    live.stage = Stage::NeedBind {
                        subscription,
                        token,
                    };
                }
            }
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::State(state),
            )))) => match state {
                ObservationState::Starting | ObservationState::Live => self.finish(NOTE_UNEXPECTED),
                other => self.apply_state(other),
            },
            FeatureReply::Query(Err(e)) | FeatureReply::Command(Err(e)) => self.finish(&e.message),
            _ => self.finish(NOTE_UNEXPECTED),
        }
    }

    /// Whether an answer to `GetAgentObservation` shows `scope` to be valid:
    /// a live snapshot, or the run stopped under the same incarnation. Anything
    /// else (revoked, unavailable, a refusal, an unknown outcome, a reply of
    /// another shape) does not confirm it. The host also refuses, rather than
    /// answers, when the scope is lost between its snapshot and its own check.
    fn confirms(reply: &FeatureReply, scope: &ObservationScope) -> bool {
        match reply {
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::Snapshot(snapshot),
            )))) => {
                snapshot.scope == *scope
                    && matches!(
                        snapshot.state,
                        ObservationState::Starting
                            | ObservationState::Live
                            | ObservationState::Stopped
                    )
            }
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::State(state),
            )))) => *state == ObservationState::Stopped,
            _ => false,
        }
    }

    fn on_snapshot_reply(&mut self, scope: ObservationScope, reply: FeatureReply) {
        if !Self::confirms(&reply, &scope) {
            self.suspect_in(&scope.project, &scope.thread);
        }
        if self.settle(&scope, &reply) {
            return;
        }
        if !self.live.as_ref().is_some_and(|l| l.scope == scope) {
            // The watch ended before this answer: only a revocation the core
            // states still matters.
            let stated = matches!(
                &reply,
                FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                    ObservationReply::State(ObservationState::Revoked)
                ),)))
            ) || matches!(&reply, FeatureReply::Query(Ok(QueryReply::Browser(
                    BrowserReply::AgentObservation(ObservationReply::Snapshot(s)),
                )))
                    if s.scope == scope && s.state == ObservationState::Revoked);
            if stated {
                self.revoke_scope(&scope);
            }
            return;
        }
        let Some(live) = &mut self.live else { return };
        live.snapshot_in_flight = false;
        match reply {
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::Snapshot(snapshot),
            )))) if snapshot.scope == scope && snapshot.validate().is_ok() => {
                let newer = live
                    .snapshot
                    .as_ref()
                    .is_none_or(|old| snapshot.revision >= old.revision);
                let state = snapshot.state;
                if newer {
                    live.snapshot = Some(*snapshot);
                }
                self.apply_state(state);
            }
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                ObservationReply::State(state),
            )))) => self.apply_state(state),
            _ => {}
        }
    }

    fn flush(&mut self, ctx: &mut FeatureContext<'_>) {
        for tag in std::mem::take(&mut self.cancels) {
            ctx.cancel_data(tag);
        }
        if !ctx.reads_held() {
            self.dispatch_verify(ctx);
        }
        while let Some(subscription) = self.outbox.pop_front() {
            let tag = self.tag();
            self.requests.insert(tag, Request::Unsubscribe);
            ctx.command(
                tag,
                Command::Browser(BrowserCommand::UnsubscribeAgentFrames { subscription }),
            );
        }
    }

    /// Reads the list of the thread of the lane run that was chosen, once for the choice.
    fn drive_cross(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if self.cross != Cross::Unknown || self.hold.as_ref().is_some_and(|h| h.target == target) {
            return;
        }
        let tag = self.tag();
        self.requests
            .insert(tag, Request::CrossList(target.clone()));
        self.cross = Cross::Loading;
        ctx.query(
            tag,
            Query::Browser(BrowserQuery::ListAgentRuns {
                project: target.project,
                thread: target.thread,
            }),
        );
    }

    /// `watch`: something on screen shows the target, so it may be subscribed. Without it
    /// the list of runs is still kept, and nothing is started.
    fn drive(&mut self, ctx: &mut FeatureContext<'_>, watch: bool) {
        let (Some(project), Some(thread)) = (
            ctx.selection().project.clone(),
            ctx.selection().thread.clone(),
        ) else {
            return;
        };
        let cross = self.is_cross(&thread);
        // One list at a time, whatever asked for it.
        let listing = self
            .requests
            .values()
            .any(|r| matches!(r, Request::List { .. }));
        if (matches!(self.runs, Runs::Unknown) || self.relist)
            && !matches!(self.runs, Runs::Loading)
            && !listing
        {
            // A first list, a list after the area was shown again, a run not known and
            // the user's retries: nothing is subscribed until this answer is in.
            let tag = self.tag();
            self.requests.insert(
                tag,
                Request::List {
                    project: project.clone(),
                    thread: thread.clone(),
                    background: false,
                },
            );
            self.runs = Runs::Loading;
            self.relist = false;
            self.list_error = None;
            self.list_next = None;
            ctx.query(
                tag,
                Query::Browser(BrowserQuery::ListAgentRuns { project, thread }),
            );
        } else if !listing
            && !self.relist
            && matches!(self.runs, Runs::Loaded(_))
            && self.list_error.is_none()
            && self.list_next.is_some_and(|next| self.clock.now() >= next)
        {
            // The period: the runs on screen stay as they are until the answer.
            let tag = self.tag();
            self.requests.insert(
                tag,
                Request::List {
                    project: project.clone(),
                    thread: thread.clone(),
                    background: true,
                },
            );
            self.list_next = None;
            ctx.query(
                tag,
                Query::Browser(BrowserQuery::ListAgentRuns { project, thread }),
            );
        }
        // A page of a lane's run that a pane chose: its own thread's list is read once, here,
        // and not on the period nor for any run nobody chose.
        if cross && watch {
            self.drive_cross(ctx);
        }
        if watch
            && self.live.is_none()
            && !self
                .requests
                .values()
                .any(|r| matches!(r, Request::Subscribe(_)))
            && let Some(target) = &self.target
            && self.hold.as_ref().is_none_or(|h| h.target != *target)
            && let Some(scope) = self.candidate(cross)
        {
            let tag = self.tag();
            self.requests.insert(tag, Request::Subscribe(scope.clone()));
            ctx.command(
                tag,
                Command::Browser(BrowserCommand::SubscribeAgentFrames {
                    scope: scope.clone(),
                }),
            );
            self.live = Some(Live {
                scope,
                stage: Stage::Subscribing(tag),
                snapshot: None,
                snapshot_in_flight: false,
                stale: true,
                shown: None,
            });
        }
        let Some(live) = &self.live else { return };
        let scope = live.scope.clone();
        match live.stage.clone() {
            Stage::NeedToken(subscription) => {
                let tag = self.tag();
                self.requests.insert(
                    tag,
                    Request::Token {
                        scope,
                        subscription: subscription.clone(),
                    },
                );
                ctx.query(
                    tag,
                    Query::Browser(BrowserQuery::GetAgentSubscription {
                        subscription: subscription.clone(),
                    }),
                );
                if let Some(live) = &mut self.live {
                    live.stage = Stage::Token(subscription);
                }
            }
            Stage::NeedBind {
                subscription,
                token,
            } => {
                let data = self.tag();
                ctx.start_data(
                    data,
                    DataSource::AgentFrames {
                        scope,
                        subscription: subscription.clone(),
                        token,
                    },
                );
                if let Some(live) = &mut self.live {
                    live.stage = Stage::Binding { data, subscription };
                }
            }
            _ => {}
        }
        let Some(live) = &mut self.live else { return };
        if live.stale && !live.snapshot_in_flight {
            live.stale = false;
            live.snapshot_in_flight = true;
            let scope = live.scope.clone();
            let tag = self.tag();
            self.requests.insert(tag, Request::Snapshot(scope.clone()));
            ctx.query(
                tag,
                Query::Browser(BrowserQuery::GetAgentObservation { scope }),
            );
        }
    }

    /// Take the latest frame of the stream, once, and put it on the screen.
    fn ingest(&mut self, ctx: &mut FeatureContext<'_>, egui_ctx: &egui::Context) {
        let now = self.clock.now();
        let Some(live) = &mut self.live else { return };
        let Some(data) = live.stage.data() else {
            return;
        };
        let Some(DataPayload::AgentFrame(frame)) = ctx.take_data(data) else {
            return;
        };
        let last = live.shown.as_ref().and_then(|s| s.picture.sequence);
        if frame.start.scope != live.scope || last.is_some_and(|last| frame.start.sequence <= last)
        {
            return;
        }
        let Ok(image) = pixels::rgba_to_image(&frame) else {
            return;
        };
        let tab = frame.start.tab.clone();
        let changed = live.shown.as_ref().is_none_or(|s| s.tab != tab);
        let shown = live.shown.get_or_insert_with(|| Shown {
            picture: Picture::default(),
            tab: tab.clone(),
            at: now,
        });
        shown.at = now;
        shown.picture.show(
            egui_ctx,
            "agent-observation",
            image,
            Some(frame.start.sequence),
        );
        shown.tab = tab;
        if changed {
            live.stale = true;
        }
        let run = live.scope.run.clone();
        self.stopped.retain(|s| s.scope.run != run);
    }
}

impl Feature for ObservationFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Browser
    }

    fn title(&self) -> &'static str {
        "Agent observation"
    }

    fn reset(&mut self) {
        self.forget_session();
    }

    fn disconnected(&mut self) {
        self.forget_session();
    }

    fn selection_changed(&mut self, ctx: &mut FeatureContext<'_>) {
        if let Some(live) = self.live.take() {
            self.release_stage(&live.stage);
        }
        self.stopped.clear();
        self.verify.clear();
        self.runs = Runs::Unknown;
        self.relist = false;
        self.list_error = None;
        self.list_next = None;
        self.hold = None;
        self.navigated = false;
        // A reply still to come for a subscription is answered with its release.
        self.requests.retain(|_, r| {
            !matches!(
                r,
                Request::List { .. }
                    | Request::CrossList(_)
                    | Request::Snapshot(_)
                    | Request::Verify(_)
            )
        });
        self.cross = Cross::Unknown;
        let selection = ctx.selection();
        self.lead = selection.thread.clone();
        if self.target.as_ref().is_some_and(|t| {
            selection.project.as_ref() != Some(&t.project)
                || selection.thread.as_ref() != Some(&t.thread)
        }) {
            self.target = None;
        }
        if self.target.is_none() {
            self.target_cross = false;
        }
        self.flush(ctx);
    }

    fn event(&mut self, event: &UiEvent) {
        let UiEvent::Browser(BrowserEvent::AgentObservationChanged(changed)) = event else {
            return;
        };
        // The revision is not compared: a state change may come with the same one.
        if changed.state == ObservationState::Revoked {
            let ends_live = self
                .live
                .as_ref()
                .is_some_and(|l| l.stage.subscription() == Some(&changed.subscription));
            self.suspect();
            if ends_live {
                self.finish(NOTE_ENDED);
            }
            return;
        }
        if let Some(live) = &mut self.live
            && live.stage.subscription() == Some(&changed.subscription)
        {
            match changed.state {
                ObservationState::Starting | ObservationState::Live => live.stale = true,
                other => self.apply_state(other),
            }
        }
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        let Some(request) = self.requests.remove(&tag) else {
            return;
        };
        match request {
            Request::List {
                project,
                thread,
                background,
            } => {
                let expected = if background {
                    matches!(self.runs, Runs::Loaded(_))
                } else {
                    matches!(self.runs, Runs::Loading)
                };
                if !expected {
                    return;
                }
                let failure = match reply {
                    FeatureReply::Query(Ok(QueryReply::Browser(
                        BrowserReply::AgentObservation(ObservationReply::Runs { scopes }),
                    ))) => {
                        self.on_runs(&project, &thread, scopes);
                        self.list_error = None;
                        self.list_next = Some(self.clock.now() + RELIST_PERIOD);
                        return;
                    }
                    FeatureReply::Query(Ok(QueryReply::Browser(
                        BrowserReply::AgentObservation(ObservationReply::State(state)),
                    ))) => state_note(state).to_owned(),
                    FeatureReply::Query(Err(e)) | FeatureReply::Command(Err(e)) => e.message,
                    _ => NOTE_UNEXPECTED.to_owned(),
                };
                self.suspect_in(&project, &thread);
                self.list_next = None;
                if background {
                    // What was found stays on screen; the period waits for Retry list.
                    self.list_error = Some(failure);
                } else {
                    self.runs = Runs::Failed(failure);
                }
            }
            Request::CrossList(target) => self.on_cross_list(&target, reply),
            Request::Snapshot(scope) => self.on_snapshot_reply(scope, reply),
            Request::Verify(scope) => {
                self.settle(&scope, &reply);
            }
            Request::Subscribe(scope) => self.on_subscribe_reply(scope, reply, tag),
            Request::Token {
                scope,
                subscription,
            } => self.on_token_reply(scope, subscription, reply),
            Request::Unsubscribe => {}
        }
    }

    fn data(&mut self, tag: u64, notice: DataNotice) {
        let Some(live) = &mut self.live else { return };
        let (subscription, streaming) = match &live.stage {
            Stage::Binding { data, subscription } if *data == tag => (subscription.clone(), false),
            Stage::Streaming { data, subscription } if *data == tag => (subscription.clone(), true),
            _ => return,
        };
        match notice {
            DataNotice::Started => {
                if !streaming {
                    live.stage = Stage::Streaming {
                        data: tag,
                        subscription,
                    };
                }
            }
            DataNotice::Ready => {}
            DataNotice::Completed => self.finish(NOTE_ENDED),
            DataNotice::Failed(error) => {
                self.suspect();
                self.finish(&error.message)
            }
            DataNotice::Cancelled => self.finish(NOTE_ENDED),
        }
    }

    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        let tab_visible = visibility.is_visible();
        self.lead = ctx.selection().thread.clone();
        // The Subagents tab's panes need no expanded Browser section, only a window that is
        // up and a feature that can be used.
        let usable = visibility.available && !visibility.minimized;
        let demand = std::mem::take(&mut self.band);
        let band_watch = usable
            && self
                .target
                .as_ref()
                .is_some_and(|target| demand.watches(&target.run));
        let watching = tab_visible || band_watch;
        let discovering = watching || (usable && demand.discovers());
        if discovering && !self.was_discovering {
            // Shown again: what was asked before is asked afresh.
            self.relist = true;
        }
        if watching && !self.was_watching {
            self.hold = None;
            // Shown again: the page of a lane's run is asked for again.
            self.reset_cross();
        }
        self.was_discovering = discovering;
        self.was_watching = watching;
        if !ctx.connected() {
            return;
        }
        if !watching {
            self.end_live(None);
        }
        self.flush(ctx);
        if !discovering {
            return;
        }
        if tab_visible
            && !self.target_cross
            && let Some(target) = &self.target
        {
            let selection = ctx.selection();
            if !self.navigated
                && (selection.project.as_ref() != Some(&target.project)
                    || selection.thread.as_ref() != Some(&target.thread))
            {
                self.navigated = true;
                ctx.navigate(Navigation::SelectThread {
                    project: target.project.clone(),
                    thread: target.thread.clone(),
                });
                return;
            }
        }
        // The runs, the subscription and the picture are asked for once the cut is replaced; the
        // install forgets the session, and the pass after it starts from the list.
        if !ctx.reads_held() {
            self.drive(ctx, watching);
        }
    }

    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        let egui_ctx = ui.ctx().clone();
        self.ingest(ctx, &egui_ctx);
        if let Some(click) = self.draw(ui) {
            self.apply(click);
            egui_ctx.request_repaint();
        }
    }
}
