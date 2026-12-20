use super::*;
use workbench_protocol::namespaces::lifecycle::restart::{
    RequestCleanStop, StopFact, StopTerminal,
};

const OBSERVE_FOR: std::time::Duration = std::time::Duration::from_secs(120);

impl Flow<'_> {
    pub(super) async fn stop(&mut self, client: &WorkbenchClient, yes: bool) -> u8 {
        let admin = RestartAdmin::new(client);
        if !admin.offers_clean_stop() {
            self.warn("This core does not offer clean-stop management.");
            return exit::FAILURE;
        }
        let epoch = tokio::select! {
            _ = self.env.interrupt.as_mut() => return exit::INTERRUPTED,
            result = admin.clean_stop_epoch() => match result {
                Ok(epoch) => epoch,
                Err(error) => return self.fail(&error),
            },
        };
        let approve = if yes {
            true
        } else if !self.env.terminal {
            false
        } else if self.env.stop_confirmation.is_some() {
            self.say("Stop the core? Enter y or yes to confirm.");
            let confirm = (self.env.stop_confirmation.as_mut().unwrap())();
            tokio::select! {
                _ = self.env.interrupt.as_mut() => return exit::INTERRUPTED,
                approved = confirm => approved,
            }
        } else {
            (self.env.approve)("Stop the core? [y/N] ")
        };
        if !approve {
            self.warn("Clean stop was not sent: confirm at a terminal or use --yes.");
            return exit::FAILURE;
        }
        self.drive_stop(client, epoch, !yes && self.env.terminal)
            .await
    }

    async fn drive_stop(
        &mut self,
        client: &WorkbenchClient,
        epoch: InstanceEpoch,
        interactive: bool,
    ) -> u8 {
        let intent = |observation| RequestCleanStop {
            expected_core_epoch: epoch,
            operation_id: operation_id(),
            confirmed: true,
            observation,
        };
        let first = intent(None);
        let Ok(mut watch) = client.observe_clean_stop(&first) else {
            return self.stop_unconfirmed();
        };
        let deadline = tokio::time::sleep(OBSERVE_FOR);
        tokio::pin!(deadline);
        let mut first_reply = Some(Box::pin(client.request_clean_stop(first)));
        let mut second_reply = None;
        let mut second_watch = None;
        let mut confirm = None;
        let mut observation = None;
        let mut seen = false;
        let mut second_seen = false;
        loop {
            let update = watch.borrow_and_update().clone();
            let second = second_watch.as_mut().map(
                |watch: &mut tokio::sync::watch::Receiver<workbench_client::StopUpdate>| {
                    watch.borrow_and_update().clone()
                },
            );
            if let Some(outcome) = update
                .terminal
                .or_else(|| second.as_ref().and_then(|s| s.terminal.clone()))
            {
                return match outcome {
                    StopTerminal::Sealed {
                        seal_id,
                        seal_revision,
                    } => {
                        self.say(format!("Seal confirmed ({}, revision {}); the core may still be exiting. Check excluded graphs on the next start.", seal_id.as_str(), seal_revision.get()));
                        exit::SUCCESS
                    }
                    StopTerminal::Unsealed { reason } => {
                        self.warn(format!("Clean stop was not sealed ({reason:?}); check recovery on the next start."));
                        exit::FAILURE
                    }
                    StopTerminal::Unconfirmed { .. } => self.stop_unconfirmed(),
                };
            }
            if !seen && let Some(decision) = update.decision {
                seen = true;
                observation = match decision {
                    StopFact::OwnerAccepted { observation } => {
                        self.say("Core accepted clean stop.");
                        observation
                    }
                    StopFact::AlreadyStopping { observation } => {
                        self.say("Core is already stopping.");
                        observation
                    }
                    StopFact::OwnerRejected { reason } => {
                        self.warn(format!("Clean stop refused ({reason:?})."));
                        return exit::FAILURE;
                    }
                    StopFact::Terminal { .. } => unreachable!(),
                };
                if observation.is_some() {
                    self.say("Natural wait is in progress; new connections cannot end it.");
                    if interactive && self.env.stop_confirmation.is_some() {
                        self.say("End the natural wait now? Enter y or yes to confirm.");
                        confirm = Some((self.env.stop_confirmation.as_mut().unwrap())());
                    }
                }
            }
            if !second_seen && let Some(decision) = second.and_then(|s| s.decision) {
                second_seen = true;
                match decision {
                    StopFact::OwnerAccepted { .. } => {
                        self.say("Core accepted the request to end natural wait.")
                    }
                    StopFact::OwnerRejected { reason } => self.warn(format!(
                        "Ending natural wait refused ({reason:?}); still observing clean stop."
                    )),
                    _ => {}
                }
            }
            if matches!(
                client.connection_state(),
                workbench_client::ConnectionState::Closed(_)
            ) {
                // The reader stores a complete frame before publishing Closed.
                if matches!(watch.has_changed(), Ok(true))
                    || second_watch
                        .as_ref()
                        .is_some_and(|watch| matches!(watch.has_changed(), Ok(true)))
                {
                    continue;
                }
                return self.stop_unconfirmed();
            }
            tokio::select! {
                biased;
                _ = self.env.interrupt.as_mut() => {
                    self.warn("Stopped waiting (Ctrl-C); no signal or cancellation was sent to the core.");
                    return exit::INTERRUPTED;
                }
                _ = &mut deadline => return self.stop_unconfirmed(),
                _ = watch.changed() => {}
                _ = async {
                    match &mut second_watch {
                        Some(watch) => { let _ = watch.changed().await; }
                        None => std::future::pending().await,
                    }
                } => {}
                _ = client.closed() => {}
                reply = next(&mut first_reply) => {
                    first_reply = None;
                    match reply {
                        Ok(reply) if !seen && matches!(reply.result.as_deref(), Some(workbench_protocol::commands::CommandResult::Lifecycle(
                            workbench_protocol::namespaces::lifecycle::LifecycleResult::Accepted(AdminReceipt {
                                state: AdminOperationState::Started, ..
                            })
                        ))) => self.say("Clean-stop request registered; waiting for the owner."),
                        Err(ClientError::Server(error)) if !seen => {
                            self.warn(format!("Clean stop refused: {error}"));
                            return exit::FAILURE;
                        }
                        _ => {}
                    }
                }
                reply = next(&mut second_reply) => {
                    second_reply = None;
                    if let Err(ClientError::Server(error)) = reply && !second_seen {
                        self.warn(format!("Ending natural wait refused: {error}"));
                    }
                }
                approved = next(&mut confirm) => {
                    confirm = None;
                    if approved && let Some(observation) = observation.take() {
                        let request = intent(Some(observation));
                        if let Ok(watcher) = client.observe_clean_stop(&request) {
                            second_watch = Some(watcher);
                            second_reply = Some(Box::pin(client.request_clean_stop(request)));
                        }
                    }
                }
            }
        }
    }

    fn stop_unconfirmed(&mut self) -> u8 {
        self.warn("Clean-stop result unconfirmed. No request was resent and no core was started.");
        exit::FAILURE
    }
}

async fn next<F: Future + Unpin>(future: &mut Option<F>) -> F::Output {
    match future {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_client::fake::{FakeServer, FakeTransport};
    use workbench_protocol::{
        commands::{Command, CommandReply, CommandResult},
        envelope::{ReplyPayload, ReplyResult, RequestBody, ServerFrame},
        handshake::*,
        ids::{ClientId, CoreIdentity},
        namespaces::lifecycle::{
            LifecycleCommand, LifecycleReply, LifecycleResult,
            restart::{
                RestartCommand, RestartManagementStatus, RestartPhase, RestartReply,
                RestartRequest, RestartStatus, StopNotice, StopObservation, StopRejection,
                StopTerminalReason,
            },
        },
        queries::QueryReply,
        wire::Revision,
    };

    const EPOCH: InstanceEpoch = InstanceEpoch(5);
    #[derive(Clone, Copy)]
    enum End {
        Sealed,
        Unsealed,
        Eof,
        Deadline,
        CtrlC,
        Refused,
    }

    async fn run_case(terminal: bool, yes: bool, approvals: usize, end: End, expected_code: u8) {
        for capability in [Capability::SafeRestart, Capability::CleanStop] {
            run_with_offer(terminal, yes, approvals, end, expected_code, capability).await;
        }
    }

    async fn run_with_offer(
        terminal: bool,
        yes: bool,
        approvals: usize,
        end: End,
        expected_code: u8,
        capability: Capability,
    ) {
        let (transport, mut server) = FakeTransport::pair();
        let build = BuildInfo {
            name: "fake".into(),
            version: "0".into(),
            revision: None,
        };
        let hello = ServerHello {
            protocol_version: ProtocolVersion::CURRENT,
            capabilities: vec![Capability::Commands, Capability::Queries, capability],
            server_build: build.clone(),
            core: CoreIdentity::new("fake-core").unwrap(),
            instance_epoch: if capability == Capability::CleanStop {
                EPOCH
            } else {
                InstanceEpoch(33)
            },
            limits: WireLimits::default(),
            status: CoreStatus {
                state: CoreState::Ready,
                retention_reasons: vec![],
                running: ActivityCounts::default(),
            },
        };
        let mut config = ClientConfig::new(ClientId::new("cli").unwrap(), build);
        config.optional_capabilities.push(Capability::CleanStop);
        let (client, _) = tokio::join!(
            WorkbenchClient::connect(transport, config),
            server.handshake(&hello),
        );
        let client = client.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let target =
            ConnectTarget::new(core_instance::ConfigIdentity::new(temp.path()).unwrap()).unwrap();
        let (interrupt, interrupted) = tokio::sync::oneshot::channel();
        let mut interrupted = std::pin::pin!(async {
            let _ = interrupted.await;
        });
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut count = 0;
        let mut approve = || -> StopConfirmation {
            count += 1;
            Box::pin(std::future::ready(true))
        };
        let observer = async {
            let mut flow = Flow {
                env: AdminEnv {
                    target,
                    client: ClientConfig::new(ClientId::new("unused").unwrap(), hello.server_build),
                    policy: ReconnectPolicy::default(),
                    terminal,
                    out: &mut out,
                    err: &mut err,
                    approve: &mut |_| panic!("expected async terminal confirmation"),
                    stop_confirmation: Some(&mut approve),
                    interrupt: interrupted.as_mut(),
                },
            };
            let code = flow.stop(&client, yes).await;
            drop(client);
            code
        };
        let scenario = async {
            if capability == Capability::SafeRestart {
                let status = server.recv_request().await.unwrap();
                assert!(matches!(status.body, RequestBody::Query(_)));
                server.reply(
                    &status.request_id,
                    ReplyResult::Success(ReplyPayload::Query(QueryReply::Lifecycle(
                        LifecycleReply::Restart(RestartReply::Status(Box::new(
                            RestartManagementStatus {
                                core_epoch: EPOCH,
                                audit: Default::default(),
                                status: RestartStatus {
                                    restart_id: None,
                                    phase: RestartPhase::Running,
                                    revision: 0,
                                    blockers: vec![],
                                    blocker_total: 0,
                                    blocker_omitted: 0,
                                    active_producers: 0,
                                    cancel_reason: None,
                                },
                                diagnostic: None,
                                resolving: None,
                                refusal: None,
                            },
                        ))),
                    ))),
                );
            }
            if !terminal && !yes {
                assert!(server.recv_request().await.is_none(), "unconfirmed command");
                return;
            }
            let observation = StopObservation {
                stop_id: AdminId::new("stop-owner").unwrap(),
                connection_epoch: InstanceEpoch(7),
            };
            let first = recv_stop(&mut server).await;
            assert!(first.observation.is_none());
            notice(
                &server,
                &first,
                if matches!(end, End::Refused) {
                    StopFact::OwnerRejected {
                        reason: StopRejection::Busy,
                    }
                } else {
                    StopFact::OwnerAccepted {
                        observation: Some(observation.clone()),
                    }
                },
            );
            let request = if terminal && !yes && matches!(end, End::Sealed) {
                let second = recv_stop(&mut server).await;
                assert_ne!(second.operation_id, first.operation_id);
                assert_eq!(second.observation, Some(observation));
                notice(
                    &server,
                    &second,
                    StopFact::OwnerAccepted { observation: None },
                );
                second
            } else {
                first
            };
            match end {
                End::Sealed => notice(
                    &server,
                    &request,
                    StopFact::Terminal {
                        outcome: StopTerminal::Sealed {
                            seal_id: AdminId::new("actual-seal").unwrap(),
                            seal_revision: Revision(8),
                        },
                    },
                ),
                End::Unsealed => notice(
                    &server,
                    &request,
                    StopFact::Terminal {
                        outcome: StopTerminal::Unsealed {
                            reason: StopTerminalReason::SealNotCommitted,
                        },
                    },
                ),
                End::Eof => server.close(),
                End::Deadline => tokio::time::advance(OBSERVE_FOR).await,
                End::CtrlC => interrupt.send(()).unwrap(),
                End::Refused => {}
            }
            assert!(
                server.recv_request().await.is_none(),
                "extra stop request or readback"
            );
        };
        let (code, ()) = tokio::join!(observer, scenario);
        assert_eq!(
            code,
            expected_code,
            "out: {} err: {}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
        assert_eq!(count, approvals);
        if matches!(end, End::Eof | End::Deadline) && (terminal || yes) {
            assert!(String::from_utf8_lossy(&err).contains("unconfirmed"));
        }
    }

    async fn recv_stop(server: &mut FakeServer) -> RequestCleanStop {
        let request = server.recv_request().await.expect("stop request");
        let RequestBody::Command(Command::Lifecycle(LifecycleCommand::Restart(
            RestartCommand::Request(RestartRequest::CleanStop(stop)),
        ))) = request.body
        else {
            panic!("{request:?}")
        };
        assert!(stop.confirmed && stop.expected_core_epoch == EPOCH);
        server.reply(
            &request.request_id,
            ReplyResult::Success(ReplyPayload::Command(CommandReply::with_result(
                CommandResult::Lifecycle(LifecycleResult::Accepted(AdminReceipt {
                    operation_id: stop.operation_id.clone(),
                    state: AdminOperationState::Started,
                    outcome: AdminOutcome::Pending,
                    audit_warning: false,
                })),
            ))),
        );
        stop
    }

    fn notice(server: &FakeServer, request: &RequestCleanStop, fact: StopFact) {
        server.send(&ServerFrame::Stop(StopNotice {
            core_epoch: request.expected_core_epoch,
            operation_id: request.operation_id.clone(),
            fact,
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn only_interactive_reconfirmation_sends_a_fresh_second_request() {
        run_case(true, false, 2, End::Sealed, 0).await;
        run_case(true, true, 0, End::Sealed, 0).await;
        run_case(false, true, 0, End::Sealed, 0).await;
        run_case(false, false, 0, End::Refused, 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn receipt_is_not_success_without_the_matching_sealed_terminal() {
        for end in [End::Unsealed, End::Eof, End::Deadline, End::Refused] {
            run_case(false, true, 0, end, 1).await;
        }
        run_case(true, true, 0, End::CtrlC, 130).await;
    }
}
