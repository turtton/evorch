//! Open and wake: the requests that take a slot of the cap.
//!
//! A request is admitted against the ledger, asks the cap for a slot and, once granted, is
//! checked again, recorded and only then sent. An open creates the environment of a lane that
//! has none, and wakes it under the same reservation when the create left it not awake.

use std::sync::Arc;

use cloud::{CreateSpec, EnvState, EnvironmentId};
use storage::cloud_ledger::{
    CloudBinding, CloudBindingRead, IncarnationRefusal, NewCloudStart, StartKindTag, StartRefusal,
};

use super::{
    Actor, Answer, ControlRefusal, HaltCause, Held, Reply, Write, Written, blocking, cap_refusal,
    provider_tag,
};
use crate::cap::{
    Admission, Attribution, EnvKey, Event, OpId, OpRef, ProjectKey, Request, ReservationId,
    StartKind, ThreadKey,
};
use crate::control::ownership::{LaneEnvironment, Ownership};
use crate::control::{NoOpCause, OpResult};

#[cfg(test)]
tokio::task_local! {
    /// The operation ID of the start record a provider call is made under.
    pub(crate) static START_OP: u64;
}

/// What an open did. Once a create was sent, the open is answered with what the create did,
/// whatever becomes of the wake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenOutcome {
    /// `None` when the lane owned its environment already.
    pub create: Option<OpResult>,
    pub wake: WakeStep,
}

/// The wake of an open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeStep {
    /// The create left the environment awake.
    NotNeeded,
    /// The create did not take effect, or may not have.
    Skipped,
    Sent(OpResult),
    NotSent(ControlRefusal),
}

/// Who is to be told about a start.
pub(super) enum StartReply {
    Open {
        reply: Reply<OpenOutcome>,
        /// What the create of this open did, from when it is known.
        created: Option<OpResult>,
    },
    Wake(Reply<OpResult>),
}

impl StartReply {
    /// Answers a request for which nothing more is sent.
    pub(super) fn refuse(self, refusal: ControlRefusal) {
        match self {
            Self::Open {
                reply,
                created: Some(create),
            } => {
                let _ = reply.send(Ok(OpenOutcome {
                    create: Some(create),
                    wake: WakeStep::NotSent(refusal),
                }));
            }
            Self::Open { reply, .. } => {
                let _ = reply.send(Err(refusal));
            }
            Self::Wake(reply) => {
                let _ = reply.send(Err(refusal));
            }
        }
    }

    /// Answers with what the wake that was sent did.
    fn woken(self, result: OpResult) {
        match self {
            Self::Open { reply, created } => {
                let _ = reply.send(Ok(OpenOutcome {
                    create: created,
                    wake: WakeStep::Sent(result),
                }));
            }
            Self::Wake(reply) => {
                let _ = reply.send(Ok(result));
            }
        }
    }

    /// Answers an open whose create is not followed by a wake that is sent.
    fn created(self, create: OpResult, wake: WakeStep) {
        match self {
            Self::Open { reply, .. } => {
                let _ = reply.send(Ok(OpenOutcome {
                    create: Some(create),
                    wake,
                }));
            }
            // Only an open creates.
            Self::Wake(_) => debug_assert!(false, "a wake request sent a create"),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        match self {
            Self::Open { reply, .. } => reply.is_closed(),
            Self::Wake(reply) => reply.is_closed(),
        }
    }
}

/// A request that waits for its slot or is about to be recorded.
pub(super) struct Start {
    pub(super) thread: ThreadKey,
    project: ProjectKey,
    pub(super) env: EnvKey,
    /// `None` until the first incarnation is recorded.
    incarnation: Option<u32>,
    pub(super) reply: StartReply,
}

impl Start {
    /// Whether this request is aimed at that incarnation of its lane. One whose first
    /// incarnation is still to be recorded is aimed at none.
    pub(super) fn aims_at(&self, incarnation: u32) -> bool {
        self.incarnation == Some(incarnation)
    }
}

/// A create or wake in flight. It holds its reservation.
pub(super) struct Flight {
    pub(super) start: Start,
    op: OpRef,
    pub(super) reservation: ReservationId,
}

impl Flight {
    /// Answers a call whose result will not be used.
    pub(super) fn abandon(self) {
        if self.op.kind == StartKind::Create {
            self.start
                .reply
                .created(OpResult::Unknown, WakeStep::Skipped);
        } else {
            self.start.reply.woken(OpResult::Unknown);
        }
    }
}

/// Why nothing may be sent to an environment in this state; `None` when the lane owns it.
pub(super) fn refusal_of(state: Ownership) -> Option<ControlRefusal> {
    Some(match state {
        Ownership::Owned => return None,
        Ownership::OtherProvider => ControlRefusal::OtherProvider,
        Ownership::Ended(_) => ControlRefusal::Ended,
        // A later incarnation is the last one, so it is never the superseded one.
        Ownership::Quarantined | Ownership::Superseded => ControlRefusal::Quarantined,
        Ownership::Closed => ControlRefusal::Closed,
        Ownership::Unproven => ControlRefusal::OwnershipUnproven,
        Ownership::Unestablished => ControlRefusal::NotOpened,
    })
}

/// Why a lane lets nothing be sent. An unreadable binding is told apart from the other
/// quarantines: it is what an environment that is left alone is shown with.
pub(super) enum BindingRefusal {
    Unreadable,
    Refused(ControlRefusal),
}

impl BindingRefusal {
    /// How a request is answered.
    pub(super) const fn refusal(self) -> ControlRefusal {
        match self {
            Self::Unreadable => ControlRefusal::Quarantined,
            Self::Refused(refusal) => refusal,
        }
    }
}

impl From<ControlRefusal> for BindingRefusal {
    fn from(refusal: ControlRefusal) -> Self {
        Self::Refused(refusal)
    }
}

impl Actor {
    /// The binding of a lane this actor may send something for.
    pub(super) async fn lane_binding(
        &mut self,
        thread: &ThreadKey,
    ) -> Result<CloudBinding, ControlRefusal> {
        let binding = self.read_lane_binding(thread).await;
        binding.map_err(BindingRefusal::refusal)
    }

    /// As [`lane_binding`](Self::lane_binding), telling an unreadable binding apart.
    pub(super) async fn read_lane_binding(
        &mut self,
        thread: &ThreadKey,
    ) -> Result<CloudBinding, BindingRefusal> {
        let thread_id = thread.0.clone();
        let binding = blocking(&self.store, move |store| store.cloud_binding(thread_id)).await;
        let binding = match binding {
            Ok(None) => return Err(ControlRefusal::NotCloud.into()),
            Ok(Some(CloudBindingRead::Unreadable { .. })) => {
                return Err(BindingRefusal::Unreadable);
            }
            Ok(Some(CloudBindingRead::Bound(binding))) => binding,
            Err(error) => return Err(self.storage_failed(&error).await.into()),
        };
        if binding.provider != provider_tag(self.kind) {
            return Err(ControlRefusal::OtherProvider.into());
        }
        if binding.destroy.is_some() {
            self.retire_closed(vec![thread.clone()]);
            return Err(ControlRefusal::Closed.into());
        }
        if self.owned.quarantined_threads.contains(thread) {
            return Err(ControlRefusal::Quarantined.into());
        }
        Ok(binding)
    }

    /// The last incarnation of the lane in the table.
    pub(super) fn latest(&self, thread: &ThreadKey) -> Option<(u32, &LaneEnvironment)> {
        self.owned
            .incarnations
            .range((thread.clone(), 0)..=(thread.clone(), u32::MAX))
            .next_back()
            .map(|((_, incarnation), entry)| (*incarnation, entry))
    }

    /// Admits a request against the ledger and asks the cap for its slot.
    pub(super) async fn begin(&mut self, thread_id: String, reply: StartReply) {
        let opening = matches!(reply, StartReply::Open { .. });
        let start = match self.admit(ThreadKey(thread_id), opening).await {
            Ok((thread, project, env, incarnation)) => Start {
                thread,
                project,
                env,
                incarnation,
                reply,
            },
            Err(refusal) => return reply.refuse(refusal),
        };
        let (admission, decisions) = self.book.request(
            Request::Lane {
                thread: start.thread.clone(),
                project: start.project.clone(),
                env: start.env.clone(),
            },
            &*self.limits,
        );
        self.outbox.extend(decisions);
        match admission {
            Admission::Granted(reservation) => self.resume(start, reservation).await,
            Admission::Queued(ticket) => {
                self.waiting.insert(ticket, start);
            }
            Admission::Refused(refusal) => start.reply.refuse(cap_refusal(refusal)),
        }
    }

    /// The environment a request of the lane would start.
    async fn admit(
        &mut self,
        thread: ThreadKey,
        opening: bool,
    ) -> Result<(ThreadKey, ProjectKey, EnvKey, Option<u32>), ControlRefusal> {
        self.open_gate()?;
        let project = ProjectKey(self.lane_binding(&thread).await?.project_key);
        let Some((incarnation, entry)) = self.latest(&thread) else {
            if !opening {
                return Err(ControlRefusal::NotOpened);
            }
            let env = EnvKey {
                provider: self.kind,
                name: self.name_source.next(),
            };
            return Ok((thread, project, env, None));
        };
        // Before busy: an ended lane stays ended while its destroy is in flight.
        if matches!(entry.state, Ownership::Ended(_)) {
            return Err(ControlRefusal::Ended);
        }
        if self.busy().contains(&entry.env) {
            return Err(ControlRefusal::Busy);
        }
        match refusal_of(entry.state) {
            None => {}
            Some(ControlRefusal::NotOpened) if opening => {}
            Some(refusal) => return Err(refusal),
        }
        if self.sessions_closed(&entry.env, incarnation) {
            return Err(ControlRefusal::SessionsClosed);
        }
        let env = entry.env.clone();
        Ok((thread, project, env, Some(incarnation)))
    }

    /// Records and sends a granted request, or releases its slot and answers why not.
    pub(super) async fn resume(&mut self, mut start: Start, reservation: ReservationId) {
        // Nobody waits for it any more.
        if start.reply.is_closed() {
            return self.release(reservation);
        }
        match self.record_start(&mut start, reservation).await {
            Ok(op) => self.send(Flight {
                start,
                op,
                reservation,
            }),
            Err(refusal) => {
                self.release(reservation);
                start.reply.refuse(refusal);
            }
        }
    }

    pub(super) fn release(&mut self, reservation: ReservationId) {
        let decisions = self.book.release_reservation(reservation, &*self.limits);
        self.outbox.extend(decisions);
    }

    pub(super) fn may_send(&self) -> Result<(), ControlRefusal> {
        if *self.stop.borrow() {
            return Err(ControlRefusal::Stopped);
        }
        self.open_gate()
    }

    /// Checks the request again, commits its records and tells the cap. The ledger may have
    /// moved while it waited.
    async fn record_start(
        &mut self,
        start: &mut Start,
        reservation: ReservationId,
    ) -> Result<OpRef, ControlRefusal> {
        self.may_send()?;
        self.lane_binding(&start.thread).await?;
        let kind = self.start_kind(start)?;
        if self.busy().contains(&start.env) {
            return Err(ControlRefusal::Busy);
        }
        // A dispose that could not be recorded may have closed them while this waited.
        if let Some(incarnation) = start.incarnation
            && self.sessions_closed(&start.env, incarnation)
        {
            return Err(ControlRefusal::SessionsClosed);
        }
        let incarnation = match start.incarnation {
            Some(incarnation) => incarnation,
            None => self.first_incarnation(start).await?,
        };
        let new = NewCloudStart {
            thread_id: start.thread.0.clone(),
            incarnation,
            kind: match kind {
                StartKind::Create => StartKindTag::Create,
                StartKind::Fork => StartKindTag::Fork,
                StartKind::Wake => StartKindTag::Wake,
            },
            epoch: self.epoch,
            at_ns: self.now_ns(),
        };
        let recorded = blocking(&self.store, move |store| store.record_cloud_start(new)).await;
        let record = match recorded {
            Ok(Ok(record)) => record,
            Ok(Err(refused)) => return Err(self.start_refused(&start.thread, refused).await),
            Err(error) => return Err(self.storage_failed(&error).await),
        };
        let op = OpRef {
            thread: start.thread.clone(),
            incarnation,
            op: OpId(record.op_id),
            kind,
        };
        self.apply(vec![Event::StartRecorded {
            op: op.clone(),
            env: start.env.clone(),
            attribution: Attribution::Project(ProjectKey(record.project_key)),
            reservation,
        }]);
        // A stop may have arrived while the record was committed.
        self.may_send()?;
        Ok(op)
    }

    /// What a granted request sends.
    fn start_kind(&self, start: &Start) -> Result<StartKind, ControlRefusal> {
        let latest = self.latest(&start.thread);
        if latest.map(|(incarnation, _)| incarnation) != start.incarnation {
            return Err(ControlRefusal::Quarantined);
        }
        let Some((_, entry)) = latest else {
            return Ok(StartKind::Create);
        };
        match (refusal_of(entry.state), &start.reply) {
            (None, _) => Ok(StartKind::Wake),
            // A create that was sent is never sent again by the same request.
            (Some(ControlRefusal::NotOpened), StartReply::Open { created: None, .. }) => {
                Ok(StartKind::Create)
            }
            (Some(refusal), _) => Err(refusal),
        }
    }

    async fn first_incarnation(&mut self, start: &mut Start) -> Result<u32, ControlRefusal> {
        let (thread_id, name) = (start.thread.0.clone(), start.env.name.as_str().to_owned());
        let (epoch, at_ns) = (self.epoch, self.now_ns());
        let recorded = blocking(&self.store, move |store| {
            store.record_first_cloud_incarnation(thread_id, name, epoch, at_ns)
        })
        .await;
        let incarnation = match recorded {
            Ok(Ok(found)) => found.incarnation,
            Ok(Err(refused)) => return Err(self.incarnation_refused(&start.thread, refused).await),
            Err(error) => return Err(self.storage_failed(&error).await),
        };
        self.owned.incarnations.insert(
            (start.thread.clone(), incarnation),
            LaneEnvironment {
                env: start.env.clone(),
                project: Some(start.project.clone()),
                state: Ownership::Unestablished,
                created: Ownership::Unestablished,
            },
        );
        start.incarnation = Some(incarnation);
        Ok(incarnation)
    }

    async fn incarnation_refused(
        &mut self,
        thread: &ThreadKey,
        refused: IncarnationRefusal,
    ) -> ControlRefusal {
        match refused {
            IncarnationRefusal::StaleEpoch => self.superseded_restore().await,
            IncarnationRefusal::Fenced => self.fenced(thread),
            IncarnationRefusal::NoBinding => ControlRefusal::NotCloud,
            IncarnationRefusal::NameTaken => ControlRefusal::NameTaken,
            IncarnationRefusal::BindingUnreadable
            | IncarnationRefusal::Conflict(_)
            | IncarnationRefusal::Unreadable => ControlRefusal::Quarantined,
            IncarnationRefusal::NoRestore | IncarnationRefusal::InvalidName => {
                ControlRefusal::Storage
            }
        }
    }

    async fn start_refused(&mut self, thread: &ThreadKey, refused: StartRefusal) -> ControlRefusal {
        match refused {
            StartRefusal::StaleEpoch => self.superseded_restore().await,
            StartRefusal::Fenced => self.fenced(thread),
            StartRefusal::NoBinding => ControlRefusal::NotCloud,
            StartRefusal::BindingUnreadable
            | StartRefusal::NoIncarnation
            | StartRefusal::IncarnationUnreadable
            | StartRefusal::NotCurrentIncarnation => ControlRefusal::Quarantined,
            StartRefusal::NoRestore => ControlRefusal::Storage,
        }
    }

    async fn superseded_restore(&mut self) -> ControlRefusal {
        self.halt(HaltCause::StaleEpoch).await;
        ControlRefusal::Halted(HaltCause::StaleEpoch)
    }

    fn fenced(&mut self, thread: &ThreadKey) -> ControlRefusal {
        self.retire_closed(vec![thread.clone()]);
        ControlRefusal::Closed
    }

    /// Sends the call a committed record is about.
    fn send(&mut self, flight: Flight) {
        let env = flight.start.env.clone();
        self.changed.insert(env.clone(), self.seq);
        let key = (flight.start.thread.clone(), flight.op.incarnation);
        self.set_power(&key, None);
        let provider = Arc::clone(&self.provider);
        let creating = flight.op.kind == StartKind::Create;
        let call = async move {
            if creating {
                Answer::Create(provider.create(&CreateSpec { name: env.name }).await)
            } else {
                Answer::Wake(provider.wake(&EnvironmentId::new(env.name.as_str())).await)
            }
        };
        // Around the future of the call: a task local does not follow a spawn.
        #[cfg(test)]
        let call = START_OP.scope(flight.op.op.0, call);
        let task = self.tasks.spawn(call);
        self.starts.insert(task.id(), flight);
    }

    /// Records what a call did, only then tells the cap and the ownership table, and wakes
    /// what a create left not awake.
    pub(super) async fn started(&mut self, flight: Flight, result: OpResult) {
        let Flight {
            mut start,
            op,
            reservation,
        } = flight;
        self.changed.insert(start.env.clone(), self.seq);
        let creating = op.kind == StartKind::Create;
        let incarnation = op.incarnation;
        let write = if !creating && result == OpResult::NoOp(NoOpCause::Absent) {
            Write::WakeAbsent(op)
        } else {
            Write::Outcome { op, result }
        };
        let held = Held {
            thread: start.thread.clone(),
            incarnation,
            env: start.env.clone(),
            write,
        };
        let mut events = Vec::new();
        let written = self.write(held, &mut events).await;
        self.apply(events);
        if !creating {
            self.release(reservation);
            return start.reply.woken(result);
        }
        let OpResult::Effect { state } = result else {
            self.release(reservation);
            return start.reply.created(result, WakeStep::Skipped);
        };
        let not_owned = match written {
            Written::Held => Some(ControlRefusal::PendingWrite),
            Written::Halted(cause) => Some(ControlRefusal::Halted(cause)),
            Written::Done => self
                .owned
                .incarnations
                .get(&(start.thread.clone(), incarnation))
                .map_or(Some(ControlRefusal::Quarantined), |entry| {
                    refusal_of(entry.state)
                }),
        };
        if let Some(refusal) = not_owned {
            self.release(reservation);
            start.reply.created(result, WakeStep::NotSent(refusal));
        } else if state == EnvState::Awake {
            self.release(reservation);
            start.reply.created(result, WakeStep::NotNeeded);
        } else {
            if let StartReply::Open { created, .. } = &mut start.reply {
                *created = Some(result);
            }
            self.resume(start, reservation).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use storage::cloud_ledger::EndCause;

    use super::refusal_of;
    use crate::control::actor::ControlRefusal;
    use crate::control::ownership::{EndedBy, Ownership};

    #[test]
    fn ownership_rows_have_their_permanent_refusal() {
        let cases = [
            (Ownership::OtherProvider, ControlRefusal::OtherProvider),
            (
                Ownership::Ended(EndedBy::DestroyRecorded),
                ControlRefusal::Ended,
            ),
            (
                Ownership::Ended(EndedBy::EndRecorded(EndCause::Absent)),
                ControlRefusal::Ended,
            ),
            (
                Ownership::Ended(EndedBy::EndRecorded(EndCause::NotFound)),
                ControlRefusal::Ended,
            ),
            (
                Ownership::Ended(EndedBy::UnreadableRecord),
                ControlRefusal::Ended,
            ),
            (Ownership::Quarantined, ControlRefusal::Quarantined),
            (Ownership::Closed, ControlRefusal::Closed),
            (Ownership::Superseded, ControlRefusal::Quarantined),
            (Ownership::Unproven, ControlRefusal::OwnershipUnproven),
            (Ownership::Unestablished, ControlRefusal::NotOpened),
        ];

        for (ownership, expected) in cases {
            assert_eq!(refusal_of(ownership), Some(expected), "{ownership:?}");
        }
        assert_eq!(refusal_of(Ownership::Owned), None);
    }
}
