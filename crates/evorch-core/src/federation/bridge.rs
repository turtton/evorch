//! The link's rounds (ADR 0050 §3, §4, §6.6). Each registered `(kube context, namespace)` that
//! has work gets its own task, so a cluster that does not answer stops no other. A round
//! connects if it must, reads the journal, reads lane states, and sends queued operations; each
//! step commits what it learned before the next one starts, and nothing is learned from a
//! connection that has since been dropped.
use super::connector::{ClusterLink, FederationConnector, LinkError};
use config::FederationCluster;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};
use storage::StorageHandle;
use storage::federation_link::{
    AcceptOutcome, Anchor, Binding, IncomingPage, IncomingRow, OpAnswer, OpKind, Outbound,
    QuestionRead, RegisterOutcome, Registration, STATES_PER_ROUND, StateView, halt,
};
use tokio::sync::{Notify, watch};
use workbench_protocol::namespaces::federation::{
    AnswerDecision, AnswerGroup, CloseLane, FederationCommand, FetchJournal, GetLaneStates,
    GroupAnswer, ListLeadQuestions, OpenLane, SendInstruction,
};

/// How often a round runs when nothing asks for one sooner.
pub const POLL: Duration = Duration::from_secs(2);
/// Journal pages read in one round while the cluster reports more.
const PAGES_PER_ROUND: usize = 4;
/// Operations sent in one round: the first waiting one of each lane, lanes in order.
const OPS_PER_ROUND: usize = 8;
const JOURNAL_ROWS: u32 = 20;
const JOURNAL_BYTES: u32 = 256 * 1024;
const STATES_BYTES: u32 = 256 * 1024;
const QUESTION_PAGES: usize = 20;
/// A cluster that has not been reachable for this long is reported to the leads once.
const UNREACHABLE_AFTER: Duration = Duration::from_secs(600);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

fn now_ns() -> i64 {
    storage::system_time_to_ns(std::time::SystemTime::now()).unwrap_or(0)
}

/// How a round ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Nothing more to do until something changes or the next tick.
    Idle,
    /// More is waiting; run another round now.
    More,
    /// The binding has stopped for good. Nothing is sent or read for it again.
    Halted,
    /// The connection failed; wait before the next round.
    Failed,
}

/// What one binding's task carries between rounds. It never outlives the task.
#[derive(Default)]
pub struct LinkState {
    link: Option<Box<dyn ClusterLink>>,
    instance: Option<String>,
    failing_since: Option<Instant>,
    failures: u32,
    outage_ns: i64,
    refused_noted: bool,
    unreachable_noted: bool,
    retry_at: Option<Instant>,
}

impl LinkState {
    /// The connection is gone; the next round connects and registers again.
    fn drop_link(&mut self) {
        self.link = None;
        self.instance = None;
    }

    fn succeeded(&mut self) {
        self.failing_since = None;
        self.failures = 0;
        self.refused_noted = false;
        self.unreachable_noted = false;
        self.retry_at = None;
    }

    #[must_use]
    pub fn has_link(&self) -> bool {
        self.link.is_some()
    }
}

pub struct Bridge {
    storage: StorageHandle,
    clusters: Vec<FederationCluster>,
    connector: Arc<dyn FederationConnector>,
    wake: Arc<Notify>,
    /// Hands accepted notices to the leads' conversations.
    present: Arc<dyn Fn() + Send + Sync>,
}

impl Bridge {
    #[must_use]
    pub fn new(
        storage: StorageHandle,
        clusters: Vec<FederationCluster>,
        connector: Arc<dyn FederationConnector>,
        wake: Arc<Notify>,
        present: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            storage,
            clusters,
            connector,
            wake,
            present,
        }
    }

    /// Run until the returned task is aborted. One task per binding that exists; a binding made
    /// later is picked up on the next tick.
    #[must_use]
    pub fn spawn(self: Arc<Self>, poll: Duration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let (tick, _) = watch::channel(0_u64);
            let mut started = BTreeSet::new();
            loop {
                match self.storage.federation_bindings() {
                    Ok(bindings) => {
                        for binding in bindings {
                            if started.insert(binding.binding_id.clone()) {
                                tokio::spawn(
                                    self.clone()
                                        .run_binding(binding.binding_id, tick.subscribe()),
                                );
                            }
                        }
                    }
                    Err(error) => tracing::warn!(%error, "federation: cannot list bindings"),
                }
                tick.send_modify(|n| *n = n.wrapping_add(1));
                tokio::select! {
                    () = self.wake.notified() => {}
                    () = tokio::time::sleep(poll) => {}
                }
            }
        })
    }

    async fn run_binding(self: Arc<Self>, id: String, mut tick: watch::Receiver<u64>) {
        let mut state = LinkState::default();
        loop {
            let waiting = state.retry_at.is_some_and(|at| Instant::now() < at);
            if !waiting {
                match self.round(&id, &mut state).await {
                    Flow::More => continue,
                    Flow::Halted => return,
                    Flow::Idle | Flow::Failed => {}
                }
            }
            if tick.changed().await.is_err() {
                return;
            }
        }
    }

    fn cluster_of(&self, binding: &Binding) -> Option<&FederationCluster> {
        self.clusters.iter().find(|cluster| {
            cluster.name == binding.cluster
                && runtime::federation_link::registration_of(cluster)
                    == (binding.kube_context.clone(), binding.namespace.clone())
        })
    }

    fn note(&self, binding: &str, kind: &str, key: String, detail: Value) {
        if let Err(error) = self.storage.federation_note_link_event(
            binding.to_owned(),
            kind.to_owned(),
            key,
            detail,
            now_ns(),
        ) {
            tracing::warn!(%error, "federation: cannot record a link event");
        }
        (self.present)();
    }

    async fn halt_binding(
        &self,
        binding: &str,
        reason: &str,
        detail: &str,
        state: &mut LinkState,
    ) -> Flow {
        if let Err(error) = self.storage.federation_halt(
            binding.to_owned(),
            reason.to_owned(),
            detail.to_owned(),
            now_ns(),
        ) {
            tracing::warn!(%error, "federation: cannot record a halt");
            return Flow::Failed;
        }
        state.drop_link();
        (self.present)();
        Flow::Halted
    }

    /// A failed request or connection: drop the link, back off, report a long outage once.
    async fn failed(&self, binding: &Binding, error: LinkError, state: &mut LinkState) -> Flow {
        state.drop_link();
        let reason = match &error {
            LinkError::Refused(code) => match code.as_str() {
                "instance_mismatch" | "unknown_peer" => Some((
                    halt::INSTANCE_MISMATCH,
                    "the cluster no longer recognises the instance this core registered with",
                )),
                "cursor_ahead" => Some((
                    halt::CURSOR_AHEAD,
                    "the cluster's journal is behind the position this core has accepted",
                )),
                _ => None,
            },
            LinkError::Unreachable(_) => None,
        };
        if let Some((reason, detail)) = reason {
            return self
                .halt_binding(&binding.binding_id, reason, detail, state)
                .await;
        }
        let first = state.failing_since.is_none();
        let since = *state.failing_since.get_or_insert_with(Instant::now);
        if first {
            state.outage_ns = now_ns();
        }
        state.failures = state.failures.saturating_add(1);
        let backoff = BACKOFF_MIN
            .saturating_mul(1 << state.failures.min(6))
            .min(BACKOFF_MAX);
        state.retry_at = Some(Instant::now() + backoff);
        match &error {
            LinkError::Refused(code) if !state.refused_noted => {
                state.refused_noted = true;
                self.note(
                    &binding.binding_id,
                    "link_refused",
                    format!("link_refused:{}", state.outage_ns),
                    serde_json::json!({"cluster": binding.cluster, "code": code}),
                );
            }
            LinkError::Unreachable(detail)
                if since.elapsed() >= UNREACHABLE_AFTER && !state.unreachable_noted =>
            {
                state.unreachable_noted = true;
                self.note(
                    &binding.binding_id,
                    "link_unreachable",
                    format!("link_unreachable:{}", state.outage_ns),
                    serde_json::json!({"cluster": binding.cluster, "detail": detail}),
                );
            }
            _ => {}
        }
        Flow::Failed
    }

    /// One round for one binding.
    pub async fn round(&self, id: &str, state: &mut LinkState) -> Flow {
        match self.round_inner(id, state).await {
            Ok(flow) => flow,
            Err(error) => {
                tracing::warn!(%error, binding = id, "federation: storage failed during a round");
                state.drop_link();
                Flow::Failed
            }
        }
    }

    async fn round_inner(
        &self,
        id: &str,
        state: &mut LinkState,
    ) -> Result<Flow, storage::StorageError> {
        let Some(binding) = self.storage.federation_binding(id.to_owned())? else {
            return Ok(Flow::Idle);
        };
        if binding.halted.is_some() {
            state.drop_link();
            return Ok(Flow::Halted);
        }
        if !self.storage.federation_binding_has_work(id.to_owned())? {
            state.drop_link();
            return Ok(Flow::Idle);
        }
        // A registration that is gone, or now names another (context, namespace), is never
        // reached by guessing: the work waits and the lead is told why.
        let Some(cluster) = self.cluster_of(&binding).cloned() else {
            if !state.refused_noted {
                state.refused_noted = true;
                self.note(
                    id,
                    "link_refused",
                    format!("link_refused:unregistered:{}", binding.binding_id),
                    serde_json::json!({"cluster": binding.cluster, "code": "registration_changed"}),
                );
            }
            state.drop_link();
            return Ok(Flow::Idle);
        };
        if state.link.is_none() {
            match self.connect(&binding, &cluster, state).await? {
                None => {}
                Some(flow) => return Ok(flow),
            }
        }
        let mut present = false;
        let outcome = self.exchange(id, state, &mut present).await;
        if present {
            (self.present)();
        }
        outcome
    }

    /// Connect and register. `Some` is how the round ends; `None` means the link is ready.
    async fn connect(
        &self,
        binding: &Binding,
        cluster: &FederationCluster,
        state: &mut LinkState,
    ) -> Result<Option<Flow>, storage::StorageError> {
        let mut link = match self.connector.connect(cluster).await {
            Ok(link) => link,
            Err(error) => return Ok(Some(self.failed(binding, error, state).await)),
        };
        let peer = self.storage.federation_link_peer_id()?;
        let registered = match link.register(&peer).await {
            Ok(registered) => registered,
            Err(error) => return Ok(Some(self.failed(binding, error, state).await)),
        };
        let registration = Registration {
            instance_id: registered.instance_id.clone(),
            head_seq: registered.head_seq,
            anchor: registered.anchor.map(|a| {
                (
                    a.seq,
                    Anchor {
                        notice_id: a.notice_id,
                        body_sha256: a.body_sha256,
                    },
                )
            }),
        };
        match self.storage.federation_register_result(
            binding.binding_id.clone(),
            registration,
            now_ns(),
        )? {
            RegisterOutcome::Halted(_) => {
                state.drop_link();
                (self.present)();
                return Ok(Some(Flow::Halted));
            }
            RegisterOutcome::Ready => {}
        }
        state.instance = Some(registered.instance_id);
        state.link = Some(link);
        Ok(None)
    }

    async fn exchange(
        &self,
        id: &str,
        state: &mut LinkState,
        present: &mut bool,
    ) -> Result<Flow, storage::StorageError> {
        let peer = self.storage.federation_link_peer_id()?;
        let Some(instance) = state.instance.clone() else {
            return Ok(Flow::Failed);
        };
        let mut more = false;
        // 1. The journal.
        for _ in 0..PAGES_PER_ROUND {
            let Some(binding) = self.storage.federation_binding(id.to_owned())? else {
                return Ok(Flow::Idle);
            };
            if binding.halted.is_some() {
                return Ok(Flow::Halted);
            }
            if binding.head_seen <= binding.cursor && more {
                break;
            }
            let link = state.link.as_mut().expect("link is set");
            let page = match link
                .fetch(FetchJournal {
                    peer_id: peer.clone(),
                    expected_instance: instance.clone(),
                    after_seq: binding.cursor,
                    max_rows: JOURNAL_ROWS,
                    max_bytes: JOURNAL_BYTES,
                })
                .await
            {
                Ok(page) => page,
                Err(error) => return Ok(self.failed(&binding, error, state).await),
            };
            let incoming = IncomingPage {
                head_seq: page.head_seq,
                anchor: page.anchor.map(|a| Anchor {
                    notice_id: a.notice_id,
                    body_sha256: a.body_sha256,
                }),
                rows: page
                    .rows
                    .into_iter()
                    .map(|r| IncomingRow {
                        seq: r.seq,
                        notice_id: r.notice_id,
                        remote_lane_id: r.remote_lane_id,
                        local_lane_id: r.local_lane_id,
                        kind: r.kind,
                        terminal: r.terminal,
                        body_json: r.body_json,
                        body_sha256: r.body_sha256,
                    })
                    .collect(),
            };
            let had_rows = !incoming.rows.is_empty();
            match self.storage.federation_accept_page(
                id.to_owned(),
                binding.cursor,
                instance.clone(),
                incoming,
                now_ns(),
            )? {
                AcceptOutcome::Accepted { rows, .. } => {
                    state.succeeded();
                    *present |= rows > 0;
                    more = had_rows;
                    if !had_rows {
                        break;
                    }
                }
                AcceptOutcome::Halted(_) => {
                    state.drop_link();
                    *present = true;
                    return Ok(Flow::Halted);
                }
                // The binding moved while the page was away; read again from where it stands.
                AcceptOutcome::Stale => {
                    return Ok(Flow::More);
                }
            }
        }
        let binding = self
            .storage
            .federation_binding(id.to_owned())?
            .ok_or_else(|| storage::StorageError::FederationRejected("unknown_binding"))?;
        // 2. Current values.
        let targets = self
            .storage
            .federation_states_targets(id.to_owned(), STATES_PER_ROUND)?;
        if !targets.is_empty() {
            let link = state.link.as_mut().expect("link is set");
            match link
                .states(GetLaneStates {
                    peer_id: peer.clone(),
                    expected_instance: instance.clone(),
                    remote_lane_ids: targets,
                    max_bytes: STATES_BYTES,
                })
                .await
            {
                Ok(page) => {
                    state.succeeded();
                    let views = page
                        .lanes
                        .into_iter()
                        .map(|l| StateView {
                            remote_lane_id: l.remote_lane_id,
                            ended: l.ended,
                            state_json: l.state_json,
                        })
                        .collect();
                    self.storage.federation_apply_states(
                        id.to_owned(),
                        instance.clone(),
                        page.head_seq,
                        views,
                        page.unknown,
                        now_ns(),
                    )?;
                }
                Err(error) => return Ok(self.failed(&binding, error, state).await),
            }
        }
        // 3. Lead questions, when the cluster's count and ours disagree.
        let binding = self
            .storage
            .federation_binding(id.to_owned())?
            .ok_or_else(|| storage::StorageError::FederationRejected("unknown_binding"))?;
        if binding.questions_dirty
            && let Some(flow) = self
                .read_questions(&binding, &peer, &instance, state)
                .await?
        {
            return Ok(flow);
        }
        // 4. Operations.
        for op in self
            .storage
            .federation_next_ops(id.to_owned(), OPS_PER_ROUND)?
        {
            if let Some(flow) = self
                .send_op(&binding, &peer, &instance, &op, state, present)
                .await?
            {
                return Ok(flow);
            }
        }
        let after = self
            .storage
            .federation_binding(id.to_owned())?
            .ok_or_else(|| storage::StorageError::FederationRejected("unknown_binding"))?;
        let more_ops = !self
            .storage
            .federation_next_ops(id.to_owned(), 1)?
            .is_empty();
        Ok(if more || after.head_seen > after.cursor || more_ops {
            Flow::More
        } else {
            Flow::Idle
        })
    }

    async fn read_questions(
        &self,
        binding: &Binding,
        peer: &str,
        instance: &str,
        state: &mut LinkState,
    ) -> Result<Option<Flow>, storage::StorageError> {
        let mut cursor: Option<String> = None;
        let mut reads = Vec::new();
        for _ in 0..QUESTION_PAGES {
            let link = state.link.as_mut().expect("link is set");
            let page = match link
                .questions(ListLeadQuestions {
                    peer_id: peer.to_owned(),
                    expected_instance: instance.to_owned(),
                    cursor: cursor.clone(),
                })
                .await
            {
                Ok(page) => page,
                Err(error) => return Ok(Some(self.failed(binding, error, state).await)),
            };
            if let Ok(value) = serde_json::from_str::<Value>(&page.page_json) {
                for question in value
                    .get("questions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(id) = question.get("id").and_then(Value::as_str) {
                        reads.push(QuestionRead {
                            question_id: id.to_owned(),
                            question_json: question.to_string(),
                        });
                    }
                }
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => {
                    self.storage.federation_reconcile_questions(
                        binding.binding_id.clone(),
                        instance.to_owned(),
                        reads,
                    )?;
                    return Ok(None);
                }
            }
        }
        // More pages than one round reads: the flag stays set and the next round starts over.
        Ok(None)
    }

    /// Send one queued operation. `Some` ends the round.
    async fn send_op(
        &self,
        binding: &Binding,
        peer: &str,
        instance: &str,
        op: &Outbound,
        state: &mut LinkState,
        present: &mut bool,
    ) -> Result<Option<Flow>, storage::StorageError> {
        let lane = self.storage.federated_lane(op.lane_id.clone())?;
        let command = lane
            .as_ref()
            .and_then(|lane| command_of(op, peer, instance, lane.remote_lane_id.as_deref()));
        let Some(command) = command else {
            // The operation cannot be built (its lane has no cluster identity yet, or its
            // payload is unreadable): it is refused here, with the reason the lead can see.
            self.storage.federation_apply_answer(
                op.id,
                OpAnswer {
                    applied: false,
                    code: "operation_unavailable".to_owned(),
                    body_json: "{}".to_owned(),
                },
                now_ns(),
            )?;
            *present = true;
            return Ok(None);
        };
        // The attempt is committed before the request leaves, so a halt in between shows the
        // operation as of unknown outcome and never as unsent.
        if !self.storage.federation_mark_attempted(op.id)? {
            return Ok(Some(Flow::Halted));
        }
        let link = state.link.as_mut().expect("link is set");
        match link.operate(command).await {
            Ok(result) => {
                state.succeeded();
                self.storage.federation_apply_answer(
                    op.id,
                    OpAnswer {
                        applied: result.applied,
                        code: result.code,
                        body_json: result.body_json,
                    },
                    now_ns(),
                )?;
                *present = true;
                Ok(None)
            }
            Err(error) => Ok(Some(self.failed(binding, error, state).await)),
        }
    }
}

/// The request an operation stands for. The same operation always makes the same request, so a
/// retry after a lost reply is recognised by the cluster.
fn command_of(
    op: &Outbound,
    peer: &str,
    instance: &str,
    remote_lane: Option<&str>,
) -> Option<FederationCommand> {
    let payload: Value = serde_json::from_str(&op.payload_json).ok()?;
    let text = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
    let number = |key: &str| payload.get(key).and_then(Value::as_u64);
    let peer_id = peer.to_owned();
    let expected_instance = instance.to_owned();
    let op_id = op.op_id.clone();
    Some(match op.kind {
        OpKind::Open => FederationCommand::OpenRemoteLane(OpenLane {
            peer_id,
            expected_instance,
            op_id,
            local_lane_id: op.lane_id.clone(),
            remote_project_id: text("remote_project_id")?,
            brief_json: text("brief_json")?,
        }),
        OpKind::Send => FederationCommand::SendRemoteInstruction(SendInstruction {
            peer_id,
            expected_instance,
            op_id,
            remote_lane_id: remote_lane?.to_owned(),
            expected_management_revision: number("expected_management_revision")?,
            expected_brief_revision: number("expected_brief_revision")?,
            message: text("message")?,
        }),
        OpKind::Close => FederationCommand::CloseRemoteLane(CloseLane {
            peer_id,
            expected_instance,
            op_id,
            remote_lane_id: remote_lane?.to_owned(),
            ready_seq: number("ready_seq")?,
            expected_management_revision: number("expected_management_revision")?,
            expected_request_revision: number("expected_request_revision")?,
            note: text("note")?,
        }),
        OpKind::Answer => {
            let decision = payload.get("decision")?;
            let decision = match decision.get("type").and_then(Value::as_str)? {
                "answer" => AnswerDecision::Answer {
                    answers: decision
                        .get("answers")?
                        .as_array()?
                        .iter()
                        .map(|a| {
                            Some(GroupAnswer {
                                question_id: a.get("question_id")?.as_str()?.to_owned(),
                                text: a.get("text")?.as_str()?.to_owned(),
                            })
                        })
                        .collect::<Option<Vec<_>>>()?,
                },
                "route_to_user" => AnswerDecision::RouteToUser {
                    note: decision
                        .get("note")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                },
                _ => return None,
            };
            FederationCommand::AnswerRemoteGroup(AnswerGroup {
                peer_id,
                expected_instance,
                op_id,
                remote_lane_id: remote_lane?.to_owned(),
                group_id: text("group_id")?,
                management_revision: number("management_revision")?,
                routing_revision: number("routing_revision")?,
                decision,
            })
        }
    })
}
