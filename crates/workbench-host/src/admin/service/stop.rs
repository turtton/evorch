use super::*;
use workbench_protocol::{
    envelope::Surface,
    namespaces::lifecycle::restart::{
        RequestCleanStop, RestartCommand, RestartRequest, StopFact, StopTerminal,
    },
};

pub type StopTerminalReader = tokio::sync::watch::Receiver<Option<StopTerminal>>;
pub type StopDelivery = Box<dyn FnOnce(StopFact, Option<StopTerminalReader>) + Send>;

/// The restart leaf connects this boundary to its existing lifecycle owner.
pub trait CleanStopIngress: Send + Sync + 'static {
    fn inspect(
        &self,
        request: &RequestCleanStop,
        connection: &VerifiedConnection,
    ) -> Option<StopFact>;

    /// Invoke submit only while the matching admission is open. The callback
    /// enqueues a writer command synchronously; no ACK or I/O is awaited here.
    fn submit_audit(
        &self,
        request: &RequestCleanStop,
        connection: &VerifiedConnection,
        submit: &mut dyn FnMut(bool) -> Result<(), AdminFailure>,
    ) -> Result<(), AdminFailure>;

    fn dispatch(
        &self,
        request: RequestCleanStop,
        connection: VerifiedConnection,
        delivery: StopDelivery,
    );
}

pub(super) fn intent(intent: &AdminIntent) -> Option<&RequestCleanStop> {
    match intent {
        LifecycleCommand::Restart(RestartCommand::Request(RestartRequest::CleanStop(r))) => Some(r),
        _ => None,
    }
}

impl AdminService {
    pub fn clean_stop_enabled(&self) -> bool {
        self.management_enabled() && self.stop.get().is_some()
    }
    pub fn install_clean_stop(&self, ingress: Arc<dyn CleanStopIngress>) {
        assert!(
            self.stop.set(ingress).is_ok(),
            "clean-stop ingress already installed"
        );
    }

    pub fn submit_clean_stop(
        self: &Arc<Self>,
        request: AuthorizedAdminRequest,
        delivery: StopDelivery,
    ) -> Result<AdminReplyReceiver, AdminFailure> {
        self.ensure_published()?;
        self.facade(AdminAction::Request, false)?;
        let owner = self.stop.get().ok_or_else(unavailable)?.clone();
        let stop = intent(&request.intent).ok_or_else(conflict)?.clone();
        let connection = local(&request.context)?;
        let request_slot = self
            .requests
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let continuation_slot = self
            .continuations
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let (tx, rx) = oneshot::channel();
        let service = self.clone();
        self.tasks
            .spawn("admin-clean-stop", move |_| async move {
                let _request_slot = request_slot;
                let _continuation_slot = continuation_slot;
                let result = service
                    .admit_stop(&request, owner.as_ref(), &stop, &connection)
                    .await;
                let (receipt, handoff) = match result {
                    Ok(result) => result,
                    Err(error) => {
                        let response = if error.code == ErrorCode::Busy
                            && let Some(fact) = owner.inspect(&stop, &connection)
                        {
                            let observed = matches!(fact, StopFact::AlreadyStopping { .. });
                            delivery(fact, None);
                            if observed {
                                Ok(stop_receipt(&stop, AdminOperationState::Unknown))
                            } else {
                                Err(error)
                            }
                        } else {
                            Err(error)
                        };
                        let _ = tx.send(response);
                        return Ok(());
                    }
                };
                let _ = tx.send(Ok(receipt));
                match handoff {
                    StopHandoff::Owner => owner.dispatch(stop, connection, delivery),
                    StopHandoff::Observed(fact) => delivery(fact, None),
                    StopHandoff::Readback => {}
                }
                Ok(())
            })
            .map_err(|_| busy())?;
        Ok(rx)
    }

    async fn admit_stop(
        &self,
        request: &AuthorizedAdminRequest,
        owner: &dyn CleanStopIngress,
        stop: &RequestCleanStop,
        connection: &VerifiedConnection,
    ) -> Result<(AdminAccepted, StopHandoff), AdminFailure> {
        local(&request.context)?;
        if let Some(fact) = owner.inspect(stop, connection) {
            return Ok((
                stop_receipt(stop, AdminOperationState::Unknown),
                StopHandoff::Observed(fact),
            ));
        }
        let entry = self.entry(&request.intent, &request.context)?;
        let key = entry.key.clone();
        match self
            .audit
            .clean_stop(owner, stop, connection, AuditWrite::Accept(entry.clone()))
            .await?
        {
            AuditReply::Reservation(AuditReservation::Created(row))
                if row.accepted.key == key
                    && row.state == AuditState::Prepared
                    && audit::same_intent(&entry, &row.accepted) => {}
            AuditReply::Reservation(
                AuditReservation::Created(row) | AuditReservation::Existing(row),
            ) => {
                if !audit::same_intent(&entry, &row.accepted) {
                    return Err(conflict());
                }
                return Ok((
                    self.readback_receipt(&request.intent, &row),
                    StopHandoff::Readback,
                ));
            }
            _ => return Err(unknown()),
        }
        match self
            .audit
            .clean_stop(
                owner,
                stop,
                connection,
                AuditWrite::Start { key: key.clone() },
            )
            .await?
        {
            AuditReply::Applied(row)
                if row.accepted.key == key
                    && row.state == AuditState::Started
                    && row.restart_id.is_none() => {}
            _ => return Err(unknown()),
        }
        local(&request.context)?;
        Ok((
            stop_receipt(stop, AdminOperationState::Started),
            StopHandoff::Owner,
        ))
    }
}

pub(super) fn local(ctx: &IngressContext) -> Result<VerifiedConnection, AdminFailure> {
    let forbidden = || {
        failure(
            ErrorCode::PermissionDenied,
            "clean stop requires a live local human",
        )
    };
    ctx.authorize().map_err(|_| forbidden())?;
    if !ctx.authority().is_verified_local()
        || !matches!(ctx.provenance().surface, Surface::Cli | Surface::Desktop)
    {
        return Err(forbidden());
    }
    ctx.authority().connection().ok_or_else(forbidden)
}

fn stop_receipt(stop: &RequestCleanStop, state: AdminOperationState) -> AdminAccepted {
    AdminAccepted {
        receipt: AdminReceipt {
            operation_id: stop.operation_id.clone(),
            state,
            outcome: AdminOutcome::Pending,
            audit_warning: false,
        },
    }
}

enum StopHandoff {
    Owner,
    Observed(StopFact),
    Readback,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::restart::{HostRestartGate, HostRestartPhase};
    use std::sync::atomic::AtomicBool;
    use workbench_protocol::{
        envelope::Provenance,
        ids::{ClientId, RunId},
        namespaces::lifecycle::{
            AdminId,
            restart::{StopObservation, StopRejection},
        },
    };

    struct Port(tokio::sync::mpsc::UnboundedSender<(AuditWrite, AuditReplyCallback)>);
    impl AuditPort for Port {
        fn submit(
            &self,
            write: AuditWrite,
            ack: AuditReplyCallback,
        ) -> Result<(), storage::StorageError> {
            self.0
                .send((write, ack))
                .map_err(|_| storage::StorageError::Io("test port closed".into()))
        }
    }

    struct Owner(AtomicBool);
    impl CleanStopIngress for Owner {
        fn inspect(
            &self,
            request: &RequestCleanStop,
            connection: &VerifiedConnection,
        ) -> Option<StopFact> {
            if request.observation.is_none() {
                return Some(StopFact::AlreadyStopping {
                    observation: Some(observation(connection)),
                });
            }
            (!self.0.load(Ordering::SeqCst)).then_some(StopFact::OwnerRejected {
                reason: StopRejection::ObservationChanged,
            })
        }
        fn submit_audit(
            &self,
            _: &RequestCleanStop,
            _: &VerifiedConnection,
            submit: &mut dyn FnMut(bool) -> Result<(), AdminFailure>,
        ) -> Result<(), AdminFailure> {
            if self.0.load(Ordering::SeqCst) {
                submit(true)
            } else {
                Err(busy())
            }
        }
        fn dispatch(&self, _: RequestCleanStop, _: VerifiedConnection, _: StopDelivery) {
            panic!("the test drives admission before dispatch");
        }
    }

    fn observation(conn: &VerifiedConnection) -> StopObservation {
        StopObservation {
            stop_id: AdminId::new("live-stop").unwrap(),
            connection_epoch: conn.epoch(),
        }
    }

    #[tokio::test]
    async fn clean_stop_requires_a_live_local_human() {
        use workbench_authority::{TransportAuthority, test_support};
        let person = || Provenance::human(Surface::Cli, ClientId::new("operator").unwrap());
        let (authority, lease) = test_support::local();
        assert!(local(&IngressContext::new(person(), authority.clone())).is_ok());
        let agent = Provenance::agent(RunId::new("run").unwrap());
        assert!(local(&IngressContext::new(agent, authority.clone())).is_err());
        assert!(local(&IngressContext::system(person())).is_err());
        let (web, _web_lease) = test_support::web(
            "operator",
            tokio::time::Instant::now() + std::time::Duration::from_secs(10),
        );
        assert!(
            local(&IngressContext::new(
                Provenance::human(Surface::Web, ClientId::new("operator").unwrap()),
                TransportAuthority::from_web_context(Some(&web)),
            ))
            .is_err()
        );
        drop(lease);
        assert!(local(&IngressContext::new(person(), authority)).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_accept_ack_never_submits_start_or_finalize_past_the_cut() {
        let (tx, mut writes) = tokio::sync::mpsc::unbounded_channel();
        let gate = HostRestartGate::default();
        gate.transition(1, HostRestartPhase::ShuttingDown);
        let service = AdminService::new(
            AdminAudit::new(Arc::new(Port(tx)), gate.clone()),
            AreaTasks::new(tokio::runtime::Handle::current()),
            InstanceEpoch(4),
        );
        service.publish_for_test();
        let (authority, _lease) = workbench_authority::test_support::local();
        let context = IngressContext::new(
            Provenance::human(Surface::Cli, ClientId::new("local").unwrap()),
            authority,
        );
        let connection = local(&context).unwrap();
        let owner = Owner(AtomicBool::new(true));
        let mut request = RequestCleanStop {
            expected_core_epoch: service.epoch(),
            operation_id: AdminId::new("late-intent").unwrap(),
            confirmed: true,
            observation: None,
        };
        let authorize = |request: RequestCleanStop| {
            service
                .authorize_request(
                    context.clone(),
                    LifecycleCommand::Restart(RestartCommand::Request(RestartRequest::CleanStop(
                        request,
                    ))),
                )
                .unwrap()
        };
        let preflight = service
            .admit_stop(&authorize(request.clone()), &owner, &request, &connection)
            .await
            .unwrap();
        assert!(matches!(
            preflight.1,
            StopHandoff::Observed(StopFact::AlreadyStopping { .. })
        ));
        assert!(
            writes.try_recv().is_err(),
            "late first intent must not create an audit row"
        );
        request.observation = Some(observation(&connection));
        request.operation_id = AdminId::new("second-request").unwrap();
        let authorized = authorize(request.clone());
        let admission = service.admit_stop(&authorized, &owner, &request, &connection);
        let writer = async {
            let (AuditWrite::Accept(accepted), ack) = writes.recv().await.unwrap() else {
                panic!("expected durable Accept")
            };
            owner.0.store(false, Ordering::SeqCst);
            tokio::select! {
                biased;
                _ = gate.drained() => panic!("the queued Accept must hold its writer fence"),
                _ = std::future::ready(()) => {}
            }
            ack(Ok(AuditReply::Reservation(AuditReservation::Created(
                AuditRecord {
                    accepted,
                    state: AuditState::Prepared,
                    restart_id: None,
                    outcome: None,
                    finished_at_ms: None,
                },
            ))));
        };
        let (result, ()) = tokio::join!(admission, writer);
        assert!(matches!(result, Err(error) if error.code == ErrorCode::Busy));
        gate.drained().await;
        assert!(
            writes.try_recv().is_err(),
            "no stop writer command between the cut and seal"
        );
    }
}
