use super::args::AdminCommand;
mod recovery;
mod stop;
use core_launcher::{
    ConnectedCore,
    diagnostics::{
        connect::{Attempt, ConnectTarget, attempt},
        reconnect::{
            ReconnectPolicy, Reconnected, Target, clock_now, reconnect_after_planned_restart,
        },
    },
};
use std::{future::Future, io::Write, pin::Pin};
use workbench_client::{
    ClientConfig, ClientError, Subscription, TransportError, WorkbenchClient,
    restart::{
        confirmation::confirm,
        intent::{
            IntentError, cancel_restart, cancellable, interrupt_shell, plan_restart,
            request_restart, select_blocker, stale_binding,
        },
        reconnect::{EvidenceObserver, PlannedEvidence},
        resume::{check_started, plan_resume, subscribe_request},
        session::{AdminError, RestartAdmin},
        view::{
            ReconnectView, describe_blockers, describe_diagnostic, describe_failure,
            describe_pre_attempt_refusal, describe_receipt, describe_reconnect,
            describe_resolution, describe_status, describe_targets, diagnostic_of, holds_a_shell,
            phase_name,
        },
    },
};
use workbench_protocol::{
    events::{EventCursor, SubscriptionScope, UiEvent},
    namespaces::lifecycle::{
        AdminId, AdminOperationState, AdminOutcome, AdminReceipt, LifecycleEvent,
    },
};

use super::super::core_client::exit;

/// Everything the command needs from outside, so that the end-to-end tests can
/// give it a socket, a terminal and a Ctrl-C of their own.
pub struct AdminEnv<'a> {
    pub target: ConnectTarget,
    pub client: ClientConfig,
    pub policy: ReconnectPolicy,
    /// Whether a person can be asked.
    pub terminal: bool,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    /// Ask the person; only used when `terminal` and no `--yes` was given.
    pub approve: &'a mut dyn FnMut(&str) -> bool,
    pub stop_confirmation: Option<&'a mut dyn FnMut() -> StopConfirmation>,
    /// Completes when the person pressed Ctrl-C.
    pub interrupt: Pin<&'a mut dyn Future<Output = ()>>,
}

pub type StopConfirmation = Pin<Box<dyn Future<Output = bool> + Send>>;

pub async fn run(command: AdminCommand, env: AdminEnv<'_>) -> u8 {
    Flow { env }.dispatch(command).await
}

struct Flow<'a> {
    env: AdminEnv<'a>,
}

enum Waited {
    Interrupted,
    Reread,
    Resubscribe,
    Lost,
}

enum ReadFailed {
    Lost,
    Busy,
    Completed(AdminReceipt),
    Fatal(AdminError),
}

fn unavailable(error: &ClientError) -> bool {
    use workbench_protocol::{ErrorCode, RetryAdvice};
    matches!(error, ClientError::Server(e) if
        matches!(e.code, ErrorCode::Busy | ErrorCode::Draining)
        && e.retry != RetryAdvice::UserActionRequired)
}

impl From<AdminError> for ReadFailed {
    fn from(error: AdminError) -> Self {
        if lost(&error) {
            Self::Lost
        } else if matches!(&error, AdminError::Client(e) if unavailable(e)) {
            Self::Busy
        } else {
            Self::Fatal(error)
        }
    }
}

type Rebuilt = (WorkbenchClient, Subscription, Option<AdminReceipt>);
type Readback = (WorkbenchClient, Subscription, AdminReceipt);

fn operation_id() -> AdminId {
    AdminId::new(format!("cli-{}", uuid::Uuid::new_v4())).expect("a uuid is an admin id")
}

async fn management_subscription(client: &WorkbenchClient) -> Result<Subscription, ClientError> {
    client
        .subscribe(workbench_protocol::events::Subscribe {
            scope: SubscriptionScope::Management,
            after: None,
        })
        .await
}

fn lost(error: &AdminError) -> bool {
    matches!(error, AdminError::Client(ClientError::Transport(_)))
}

impl Flow<'_> {
    fn say(&mut self, text: impl AsRef<str>) {
        let _ = writeln!(self.env.out, "{}", text.as_ref());
    }

    fn warn(&mut self, text: impl AsRef<str>) {
        let _ = writeln!(self.env.err, "{}", text.as_ref());
    }

    fn fail(&mut self, error: &AdminError) -> u8 {
        let text = match error {
            AdminError::Client(error) => describe_failure(error),
            other => other.to_string(),
        };
        self.warn(text);
        exit::FAILURE
    }

    fn refuse(&mut self, error: &IntentError) -> u8 {
        self.warn(format!("{error}; nothing was sent"));
        exit::FAILURE
    }

    /// Connect to the running core. Never starts one.
    async fn connect(&mut self, interruptible: bool) -> Result<WorkbenchClient, u8> {
        let result = tokio::select! {
            result = attempt(&self.env.target, &self.env.client) => result,
            _ = self.env.interrupt.as_mut(), if interruptible => return Err(exit::INTERRUPTED),
        };
        match result {
            Ok(Attempt::Ready(core)) => Ok(core.client),
            Ok(Attempt::NotRunning) => {
                self.warn(
                    "no evorch core is running for this configuration; the management CLI never starts one",
                );
                Err(exit::FAILURE)
            }
            Ok(Attempt::NotReady(why)) => {
                self.warn(format!(
                    "the core is not ready ({why}); try again when it is"
                ));
                Err(exit::FAILURE)
            }
            Err(error) => {
                self.warn(format!("cannot reach the core: {error}"));
                Err(exit::FAILURE)
            }
        }
    }

    async fn dispatch(mut self, command: AdminCommand) -> u8 {
        if !cfg!(any(target_os = "linux", windows))
            && !matches!(
                command,
                AdminCommand::Quarantine(_) | AdminCommand::Graphs(_) | AdminCommand::Stop { .. }
            )
        {
            self.warn("safe restart requires a supported desktop Core");
            return exit::FAILURE;
        }
        let client = match self
            .connect(matches!(command, AdminCommand::Stop { .. }))
            .await
        {
            Ok(client) => client,
            Err(code) => return code,
        };
        match command {
            AdminCommand::Stop { yes } => self.stop(&client, yes).await,
            AdminCommand::Targets => match RestartAdmin::new(&client).targets().await {
                Ok(targets) => {
                    for line in describe_targets(&targets) {
                        self.say(line);
                    }
                    exit::SUCCESS
                }
                Err(error) => self.fail(&error),
            },
            AdminCommand::Status => self.status(&client).await,
            AdminCommand::Request {
                target,
                yes,
                no_wait,
                interrupt_on_timeout,
            } => {
                self.request(client, target, yes, no_wait, interrupt_on_timeout)
                    .await
            }
            AdminCommand::Cancel => self.cancel(&client).await,
            AdminCommand::Interrupt { blocker, yes } => {
                self.interrupt_shell(&client, blocker, yes).await
            }
            AdminCommand::Quarantine(op) => self.quarantine(&client, op).await,
            AdminCommand::Graphs(op) => self.graphs(&client, op).await,
        }
    }

    async fn status(&mut self, client: &WorkbenchClient) -> u8 {
        match RestartAdmin::new(client).status().await {
            Ok(status) => {
                for line in describe_status(&status) {
                    self.say(line);
                }
                exit::SUCCESS
            }
            Err(error) => self.fail(&error),
        }
    }

    /// The person's yes, or the reason there is none. Asking only happens at a
    /// terminal and only without `--yes`.
    fn confirmed(
        &mut self,
        yes: bool,
        question: &str,
    ) -> Result<workbench_client::restart::confirmation::Confirmed, u8> {
        let approved = !yes && self.env.terminal && (self.env.approve)(question);
        confirm(self.env.terminal, yes, approved).map_err(|_| {
            self.warn(
                "this needs your confirmation: pass --yes, or run in a terminal and answer yes; nothing was sent",
            );
            exit::FAILURE
        })
    }

    async fn request(
        &mut self,
        client: WorkbenchClient,
        target: workbench_client::restart::intent::TargetSelector,
        yes: bool,
        no_wait: bool,
        interrupt_on_timeout: bool,
    ) -> u8 {
        let admin = RestartAdmin::new(&client);
        if !admin.offers_restart() {
            self.warn("this core does not offer safe restart; nothing was sent");
            return exit::FAILURE;
        }
        let targets = match admin.targets().await {
            Ok(targets) => targets,
            Err(error) => return self.fail(&error),
        };
        let op = operation_id();
        let binding = match plan_restart(&targets, &target, op.clone(), interrupt_on_timeout) {
            Ok(binding) => binding,
            Err(error) => return self.refuse(&error),
        };
        let status = match admin.status().await {
            Ok(status) => status,
            Err(error) => return self.fail(&error),
        };
        for line in describe_status(&status) {
            self.say(line);
        }
        self.say(format!(
            "restart target {} (revision {}) on core epoch {}: running work stops at safe points and continues in the new core",
            binding.target_id.as_str(),
            binding.target_revision.get(),
            binding.expected_core_epoch.get()
        ));
        if binding.interrupt_on_timeout {
            self.say(
                "--interrupt-on-timeout: when the wait for safe points ends, it waits at most 30 seconds more and tries to interrupt what is left. A shell, PTY, MCP call or run_js that was already dispatched is not killed. If this extra deadline is also reached, the restart is cancelled before capture or fails closed once capture has started.",
            );
        }
        let proof = match self.confirmed(yes, "Restart the core now? [y/N] ") {
            Ok(proof) => proof,
            Err(code) => return code,
        };
        // The Core can finish capture and start the handoff before the first
        // status read, even before we receive the command reply. Register
        // before the one and only send so its last event has a destination.
        let subscription = if no_wait {
            None
        } else {
            match tokio::select! {
                biased;
                () = &mut self.env.interrupt => {
                    self.warn("interrupted before sending the restart request");
                    return exit::INTERRUPTED;
                }
                result = management_subscription(&client) => result,
            } {
                Ok(subscription) => Some(subscription),
                Err(error) => return self.fail(&AdminError::Client(error)),
            }
        };
        let sent = tokio::select! {
            biased;
            () = &mut self.env.interrupt => {
                self.warn("stopped waiting for the reply (Ctrl-C): the request may already have reached the core and was not cancelled, so its outcome is unknown");
                return exit::INTERRUPTED;
            }
            sent = admin.send(request_restart(binding, proof)) => sent,
        };
        match sent {
            Ok(receipt) if receipt.operation_id != op => {
                self.warn(
                    "the core replied for another operation; the restart request was not resent",
                );
                exit::FAILURE
            }
            Ok(receipt) => {
                for line in describe_receipt(&receipt) {
                    self.say(line);
                }
                if no_wait {
                    self.say("not waiting (--no-wait); follow with `evorch core restart status`");
                    return exit::SUCCESS;
                }
                self.follow(client, op, receipt, subscription).await
            }
            Err(AdminError::Client(ClientError::Transport(TransportError::OutcomeUnknown {
                request_id,
            }))) => {
                self.warn(format!(
                    "the reply to request {request_id} was lost: the outcome is unknown and the request was not sent again"
                ));
                let evidence = subscription
                    .as_ref()
                    .and_then(|_| client.planned_restart_evidence(None));
                self.settle_unknown(op, evidence).await
            }
            Err(error) => {
                let code = self.fail(&error);
                if matches!(&error, AdminError::Client(ClientError::Server(e)) if e.code == workbench_protocol::ErrorCode::Conflict)
                {
                    self.hint_undisposed(&admin).await;
                }
                code
            }
        }
    }

    async fn cancel(&mut self, client: &WorkbenchClient) -> u8 {
        let admin = RestartAdmin::new(client);
        let status = match admin.status().await {
            Ok(status) => status,
            Err(error) => return self.fail(&error),
        };
        if !cancellable(status.status.phase) {
            self.warn(format!(
                "a restart in phase `{}` cannot be cancelled; nothing was sent",
                phase_name(status.status.phase)
            ));
            return exit::FAILURE;
        }
        let command = match cancel_restart(&status, operation_id()) {
            Ok(command) => command,
            Err(error) => return self.refuse(&error),
        };
        match admin.send(command).await {
            Ok(receipt) => {
                for line in describe_receipt(&receipt) {
                    self.say(line);
                }
                exit::SUCCESS
            }
            Err(error) => self.fail(&error),
        }
    }

    async fn interrupt_shell(
        &mut self,
        client: &WorkbenchClient,
        selector: workbench_client::restart::intent::BlockerSelector,
        yes: bool,
    ) -> u8 {
        let admin = RestartAdmin::new(client);
        if !admin.offers_restart() {
            self.warn("this core does not offer safe restart; nothing was sent");
            return exit::FAILURE;
        }
        let status = match admin.status().await {
            Ok(status) => status,
            Err(error) => return self.fail(&error),
        };
        let blockers = match admin.shell_blockers().await {
            Ok(blockers) => blockers,
            Err(error) => return self.fail(&error),
        };
        for line in describe_blockers(&blockers) {
            self.say(line);
        }
        let chosen = match select_blocker(&blockers, &selector) {
            Ok(chosen) => chosen.clone(),
            Err(error) => return self.refuse(&error),
        };
        if let Some(element) = stale_binding(&chosen.binding, &status) {
            return self.refuse(&IntentError::Stale(element));
        }
        self.say(format!(
            "interrupt the shell of run {} (blocker {}): the command running in it is stopped",
            chosen.run,
            chosen.binding.blocker_identity.as_str()
        ));
        let proof = match self.confirmed(yes, "Interrupt this shell? [y/N] ") {
            Ok(proof) => proof,
            Err(code) => return code,
        };
        match admin
            .send(interrupt_shell(chosen.binding, operation_id(), proof))
            .await
        {
            Ok(receipt) => {
                for line in describe_receipt(&receipt) {
                    self.say(line);
                }
                exit::SUCCESS
            }
            Err(error) => self.fail(&error),
        }
    }

    /// How to interrupt a shell explicitly, offered only while the core lists a
    /// shell it would accept an interrupt for right now.
    async fn interrupt_hint(
        &self,
        client: &WorkbenchClient,
        diagnostic: &workbench_protocol::namespaces::lifecycle::restart::RestartDiagnostic,
    ) -> Option<String> {
        if diagnostic.reason.is_some() || !holds_a_shell(diagnostic) {
            return None;
        }
        let blockers = RestartAdmin::new(client).shell_blockers().await.ok()?;
        let first = blockers.blockers.iter().find(|blocker| {
            blocker.binding.restart_id.as_str() == diagnostic.restart_id.as_str()
        })?;
        Some(format!(
            "interrupt it explicitly with `evorch core restart interrupt --run {}` (asks you to confirm that shell)",
            first.run
        ))
    }

    fn interrupted(&mut self, op: &AdminId) -> u8 {
        self.warn(format!(
            "stopped waiting (Ctrl-C). Nothing was cancelled or stopped: operation {} goes on in the core. Read it with `evorch core restart status`",
            op.as_str()
        ));
        exit::INTERRUPTED
    }

    fn finish(&mut self, receipt: &AdminReceipt) -> u8 {
        for line in describe_receipt(receipt) {
            self.say(line);
        }
        match receipt.outcome {
            AdminOutcome::Succeeded => exit::SUCCESS,
            _ => exit::FAILURE,
        }
    }

    /// The reply was lost, or the connection ended with nothing said about a
    /// restart. Ask once, connect-only, for the operation by its own id, on a
    /// session rebuilt as the epochs require. `Err` is the exit code.
    async fn settle_once(
        &mut self,
        op: &AdminId,
        held: Option<EventCursor>,
    ) -> Result<Readback, u8> {
        enum Settled {
            Interrupted,
            Unreachable,
            Session(Box<Result<Rebuilt, String>>),
        }
        let settled = {
            let target = &self.env.target;
            let config = &self.env.client;
            let interrupt = &mut self.env.interrupt;
            tokio::select! {
                biased;
                () = &mut *interrupt => Settled::Interrupted,
                settled = async {
                    match attempt(target, config).await {
                        Ok(Attempt::Ready(core)) => {
                            Settled::Session(Box::new(rebuild(core, held, op.clone()).await))
                        }
                        _ => Settled::Unreachable,
                    }
                } => settled,
            }
        };
        match settled {
            Settled::Interrupted => Err(self.interrupted(op)),
            Settled::Unreachable => {
                self.warn(format!(
                    "the core cannot be reached, so operation {} is unknown. It was not sent again; read `evorch core restart status` once the core is back",
                    op.as_str()
                ));
                Err(exit::FAILURE)
            }
            Settled::Session(session) => match *session {
                Ok(value) => self.require_readback(op, value),
                Err(error) => {
                    self.warn(format!(
                        "the core answered but the session could not be rebuilt: {error}"
                    ));
                    Err(exit::FAILURE)
                }
            },
        }
    }

    /// Never carry a predecessor's pending receipt past a reconnect. Only
    /// an OperationStatus for the requested id can resume this wait.
    fn require_readback(
        &mut self,
        op: &AdminId,
        (client, subscription, receipt): Rebuilt,
    ) -> Result<Readback, u8> {
        if let Some(receipt) = receipt.filter(|r| &r.operation_id == op) {
            return Ok((client, subscription, receipt));
        }
        self.warn(format!(
            "the core does not know operation {}. Its outcome is unknown and the request was not resent. Check `evorch core restart status` before asking again",
            op.as_str()
        ));
        Err(exit::FAILURE)
    }

    async fn settle_unknown(&mut self, op: AdminId, evidence: Option<PlannedEvidence>) -> u8 {
        let readback = if evidence.is_some() {
            self.recover(evidence, &op, None).await
        } else {
            self.settle_once(&op, None).await
        };
        match readback {
            Ok((_, _, receipt)) if receipt.state == AdminOperationState::Completed => {
                self.finish(&receipt)
            }
            Ok((client, subscription, receipt)) => {
                for line in describe_receipt(&receipt) {
                    self.say(line);
                }
                self.follow(client, op, receipt, Some(subscription)).await
            }
            Err(code) => code,
        }
    }

    async fn read_state(
        client: &WorkbenchClient,
        op: &AdminId,
    ) -> Result<
        (
            Option<AdminReceipt>,
            workbench_protocol::namespaces::lifecycle::restart::RestartManagementStatus,
        ),
        ReadFailed,
    > {
        let admin = RestartAdmin::new(client);
        let receipt = admin.operation(op).await?;
        match admin.status_for(op).await {
            Ok(status) => Ok((receipt, status)),
            Err(error) => match receipt {
                // A diagnostic read cannot revoke a verified terminal receipt.
                Some(r) if r.state == AdminOperationState::Completed => {
                    Err(ReadFailed::Completed(r))
                }
                _ => Err(error.into()),
            },
        }
    }

    fn unconfirmed(&mut self, op: &AdminId, cause: impl std::fmt::Display) -> u8 {
        self.warn(format!(
            "could not confirm restart operation {} ({cause}). The outcome is unknown. The request was not resent. Check `evorch core restart status`",
            op.as_str()
        ));
        exit::FAILURE
    }

    /// The final spawn fence may close management reads before the last
    /// Restarting event. Keep draining this exact subscription without
    /// repeating a refused query. Only the validated reader can turn the
    /// final event into restart evidence, even when it races EOF.
    async fn await_close(
        &mut self,
        op: &AdminId,
        client: &WorkbenchClient,
        mut subscription: Option<&mut Subscription>,
        observer: &EvidenceObserver,
        cursor: &mut Option<EventCursor>,
    ) -> Result<(), u8> {
        use workbench_client::restart::reconnect::RESTARTING_TO_READY;
        let start = client
            .planned_restart_evidence(observer.evidence().cloned())
            .map_or_else(clock_now, |e| e.observed_at);
        let limit = tokio::time::sleep_until((start + RESTARTING_TO_READY).into());
        tokio::pin!(limit);
        self.warn(format!(
            "management reads are unavailable. Waiting for the connection to close for operation {}",
            op.as_str()
        ));
        let closed = client.closed();
        tokio::pin!(closed);
        loop {
            tokio::select! {
                biased;
                () = &mut self.env.interrupt => return Err(self.interrupted(op)),
                _ = &mut closed => return Ok(()),
                () = &mut limit => return Err(self.unconfirmed(op, "the core kept the connection open")),
                event = async { subscription.as_mut().expect("guarded branch").next().await }, if subscription.is_some() => {
                    match event {
                        Some(event) => *cursor = Some(event.cursor),
                        None => subscription = None,
                    }
                }
            }
        }
    }

    async fn wait_change(
        &mut self,
        subscription: &mut Subscription,
        cursor: &mut Option<EventCursor>,
    ) -> Waited {
        // Blockers can change without a new projected core lifecycle event.
        let poll = tokio::time::sleep(std::time::Duration::from_millis(500));
        tokio::pin!(poll);
        loop {
            let event = tokio::select! {
                biased;
                () = &mut self.env.interrupt => return Waited::Interrupted,
                () = &mut poll => return Waited::Reread,
                event = subscription.next() => event,
            };
            let Some(event) = event else {
                return Waited::Lost;
            };
            *cursor = Some(event.cursor);
            if event.event.ends_subscription() {
                return Waited::Resubscribe;
            }
            // The shared reader tracks status and clears superseded notices.
            if let UiEvent::Lifecycle(
                LifecycleEvent::CoreStatusChanged { .. } | LifecycleEvent::AdminChanged { .. },
            ) = event.event
            {
                return Waited::Reread;
            }
        }
    }

    fn finish_readback(
        &mut self,
        receipt: &AdminReceipt,
        started_epoch: workbench_protocol::wire::InstanceEpoch,
        epoch: workbench_protocol::wire::InstanceEpoch,
    ) -> u8 {
        if epoch != started_epoch && receipt.outcome == AdminOutcome::Succeeded {
            self.say(format!(
                "core restarted: epoch {} to {}",
                started_epoch.get(),
                epoch.get()
            ));
        }
        self.finish(receipt)
    }

    /// Follow the operation until the core says it completed.
    async fn follow(
        &mut self,
        client: WorkbenchClient,
        op: AdminId,
        first: AdminReceipt,
        subscription: Option<Subscription>,
    ) -> u8 {
        let mut client = client;
        let mut receipt = first;
        let mut observer = EvidenceObserver::default();
        let mut cursor: Option<EventCursor> = None;
        let mut pending = subscription;
        let mut last_phase = None;
        let mut last_diagnostic = None;
        let mut last_resolution = None;
        let mut last_refusal = None;
        let started_epoch = client.server_hello().instance_epoch;
        loop {
            let epoch = client.server_hello().instance_epoch;
            if receipt.state == AdminOperationState::Completed {
                return self.finish_readback(&receipt, started_epoch, epoch);
            }
            let mut subscription = match pending.take() {
                Some(subscription) => subscription,
                None => match tokio::select! {
                    biased;
                    () = &mut self.env.interrupt => return self.interrupted(&op),
                    started = management_subscription(&client) => started,
                } {
                    Ok(subscription) => subscription,
                    Err(error) => {
                        let busy = unavailable(&error);
                        if busy
                            && let Err(code) = self
                                .await_close(&op, &client, None, &observer, &mut cursor)
                                .await
                        {
                            return code;
                        }
                        if busy || matches!(error, ClientError::Transport(_)) {
                            match self
                                .recover(
                                    client.planned_restart_evidence(observer.evidence().cloned()),
                                    &op,
                                    cursor,
                                )
                                .await
                            {
                                Ok((new_client, sub, found)) => {
                                    client = new_client;
                                    pending = Some(sub);
                                    observer = EvidenceObserver::default();
                                    receipt = found;
                                    continue;
                                }
                                Err(code) => return code,
                            }
                        }
                        return self.unconfirmed(&op, error);
                    }
                },
            };
            cursor = Some(subscription.started().high_water);
            let mut lost_connection = false;
            loop {
                match tokio::select! {
                    biased;
                    () = &mut self.env.interrupt => return self.interrupted(&op),
                    read = Self::read_state(&client, &op) => read,
                } {
                    Ok((found, status)) => {
                        observer.observe_status(&status, clock_now());
                        if last_phase != Some(status.status.phase) {
                            last_phase = Some(status.status.phase);
                            self.warn(format!(
                                "restart phase: {}",
                                phase_name(status.status.phase)
                            ));
                        }
                        let resolution = status.resolving.as_ref().filter(|r| r.operation_id == op);
                        if resolution != last_resolution.as_ref() {
                            if let Some(resolution) = resolution {
                                self.warn(describe_resolution(resolution));
                            }
                            last_resolution = resolution.cloned();
                        }
                        if let Some(found) = found {
                            receipt = found;
                        }
                        let refusal = status.refusal.as_ref().filter(|r| r.operation_id == op);
                        if refusal != last_refusal.as_ref() {
                            if let Some(refusal) = refusal {
                                self.warn(describe_pre_attempt_refusal(refusal));
                            }
                            last_refusal = refusal.cloned();
                        }
                        // Only this operation's own diagnostic is shown as the
                        // reason of this wait; another operation's is not.
                        let diagnostic = diagnostic_of(&status, &op).cloned();
                        if diagnostic != last_diagnostic {
                            if let Some(diagnostic) = &diagnostic {
                                let hint = self.interrupt_hint(&client, diagnostic).await;
                                for line in describe_diagnostic(diagnostic, hint.as_deref()) {
                                    self.warn(line);
                                }
                            } else if epoch == started_epoch {
                                self.warn(
                                    "The diagnostic for this operation is no longer available.",
                                );
                            }
                            last_diagnostic = diagnostic;
                        }
                        if receipt.state == AdminOperationState::Completed {
                            if epoch == started_epoch
                                && matches!(
                                    receipt.outcome,
                                    AdminOutcome::Failed
                                        | AdminOutcome::Cancelled
                                        | AdminOutcome::Conflict
                                )
                                && last_diagnostic.is_none()
                                && last_refusal.is_none()
                            {
                                self.warn("No restart diagnostic is available for this operation.");
                            }
                            return self.finish_readback(&receipt, started_epoch, epoch);
                        }
                    }
                    Err(ReadFailed::Lost) => {
                        lost_connection = true;
                        break;
                    }
                    Err(ReadFailed::Completed(found)) => {
                        return self.finish_readback(&found, started_epoch, epoch);
                    }
                    Err(ReadFailed::Busy) => {
                        if let Err(code) = self
                            .await_close(
                                &op,
                                &client,
                                Some(&mut subscription),
                                &observer,
                                &mut cursor,
                            )
                            .await
                        {
                            return code;
                        }
                        lost_connection = true;
                        break;
                    }
                    Err(ReadFailed::Fatal(error)) => return self.unconfirmed(&op, error),
                }
                match self.wait_change(&mut subscription, &mut cursor).await {
                    Waited::Interrupted => return self.interrupted(&op),
                    Waited::Reread => {}
                    Waited::Resubscribe => break,
                    Waited::Lost => {
                        lost_connection = true;
                        break;
                    }
                }
            }
            if !lost_connection {
                continue;
            }
            match self
                .recover(
                    client.planned_restart_evidence(observer.evidence().cloned()),
                    &op,
                    cursor,
                )
                .await
            {
                Ok((new_client, sub, found)) => {
                    client = new_client;
                    pending = Some(sub);
                    observer = EvidenceObserver::default();
                    receipt = found;
                }
                Err(code) => return code,
            }
        }
    }

    /// The connection ended. Only a restart the core announced is waited for;
    /// the wait is connect-only, within the fixed deadlines, and the session is
    /// rebuilt from a snapshot of the successor, never from the old cursor.
    async fn recover(
        &mut self,
        evidence: Option<PlannedEvidence>,
        op: &AdminId,
        held: Option<EventCursor>,
    ) -> Result<Readback, u8> {
        let Some(evidence) = evidence else {
            self.warn(format!(
                "the connection to the core ended and the core had not said a restart was under way, so this is not treated as a planned restart (operation {} was not sent again)",
                op.as_str()
            ));
            return self.settle_once(op, held).await;
        };
        self.warn("the core is restarting: waiting for its successor (connect only; no new core is started)");
        let connector = Target {
            target: &self.env.target,
            client: &self.env.client,
        };
        let policy = self.env.policy;
        let mut printed: Option<(workbench_client::restart::reconnect::Stage, u64)> = None;
        let err = &mut *self.env.err;
        let wait = reconnect_after_planned_restart(
            &connector,
            &evidence,
            policy,
            |view: ReconnectView| {
                let key = (view.stage, view.remaining.as_secs() / 10);
                if printed != Some(key) {
                    printed = Some(key);
                    let _ = writeln!(err, "{}", describe_reconnect(&view));
                }
            },
            |core: ConnectedCore| rebuild(core, held, op.clone()),
        );
        let outcome = tokio::select! {
            biased;
            () = &mut self.env.interrupt => return Err(self.interrupted(op)),
            outcome = wait => outcome,
        };
        match outcome {
            Ok(Reconnected::Successor { epoch, value }) => {
                self.warn(format!(
                    "reconnected to the successor core (epoch {} to {}); session rebuilt from a snapshot",
                    evidence.predecessor_epoch.get(),
                    epoch.get()
                ));
                self.require_readback(op, value)
            }
            Ok(Reconnected::Predecessor {
                value: (_, _, found),
            }) => {
                self.warn("the core did not restart: it still serves at the same epoch (the restart was cancelled or rolled back)");
                if let Some(found) = &found {
                    for line in describe_receipt(found) {
                        self.say(line);
                    }
                }
                Err(exit::FAILURE)
            }
            Err(error) => {
                self.warn(format!(
                    "{error}; operation {} was not resent. Read it with `evorch core restart status`",
                    op.as_str()
                ));
                Err(exit::FAILURE)
            }
        }
    }
}

/// The session on a core that came back: choose the plan from the epochs, read
/// the snapshot that plan requires, and ask for the operation by its own id.
async fn rebuild(
    core: ConnectedCore,
    held: Option<EventCursor>,
    op: AdminId,
) -> Result<Rebuilt, String> {
    let client = core.client;
    let epoch = client.server_hello().instance_epoch;
    let plan = plan_resume(held, epoch);
    let subscription = client
        .subscribe(subscribe_request(SubscriptionScope::Management, &plan))
        .await
        .map_err(|e| e.to_string())?;
    check_started(&plan, subscription.started(), epoch).map_err(|e| e.to_string())?;
    let receipt = RestartAdmin::new(&client)
        .operation(&op)
        .await
        .map_err(|e| e.to_string())?;
    Ok((client, subscription, receipt))
}
