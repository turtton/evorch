use super::*;
use crate::network_guard::DestinationChecks;

/// Schema-validated call bound to its immutable executor and exact arguments.
pub struct ValidatedToolCall {
    executor: Arc<ToolExecutor>,
    ctx: ToolExecutionContext,
    name: String,
    id: String,
    args: serde_json::Value,
    action: Action,
    search_provider: Option<Arc<dyn crate::search::SearchProvider>>,
}

/// Single-use call whose pre-execution approval has been resolved.
pub struct PreparedToolCall(ValidatedToolCall);

impl ToolExecutor {
    /// Validate a runtime-owned tool schema without executing its dispatcher.
    ///
    /// # Errors
    /// Returns InvalidSchema or InvalidArgs when validation fails.
    pub fn validate_schema(
        name: &str,
        schema: &serde_json::Value,
        args: &serde_json::Value,
    ) -> Result<(), ToolError> {
        schema::validate_args(&schema::compile(name, schema)?, args)
    }

    /// [`Self::validate_schema`] reporting only where the arguments do not match: the
    /// instance paths, which carry no argument value.
    ///
    /// # Errors
    /// The instance paths of every violation; empty when the schema does not compile.
    pub fn validate_schema_paths(
        name: &str,
        schema: &serde_json::Value,
        args: &serde_json::Value,
    ) -> Result<(), Vec<String>> {
        let validator = schema::compile(name, schema).map_err(|_| Vec::new())?;
        let paths: Vec<String> = validator
            .iter_errors(args)
            .map(|error| error.instance_path().as_str().to_owned())
            .collect();
        if paths.is_empty() { Ok(()) } else { Err(paths) }
    }

    /// Publish a preflight validation failure at its original execution position.
    /// This preserves legacy Started/Completed event pairs without running a tool.
    pub fn report_invalid_call(
        &self,
        ctx: &ToolExecutionContext,
        name: &str,
        id: &str,
        args: serde_json::Value,
        error: &ToolError,
    ) {
        if !self.tools.contains_key(name) {
            return;
        }
        self.event_bus.emit(Event::new(ToolEvent::ToolStarted {
            tool_name: name.to_owned(),
            call_id: id.to_owned(),
            input: Some(args),
            run_id: Some(ctx.run_id.clone()),
            parent_call_id: ctx.parent_call_id.clone(),
        }));
        if let ToolError::ExecutionDenied { reason, .. } = error {
            self.event_bus.emit(Event::new(ToolEvent::ExecutionDenied {
                tool_name: name.to_owned(),
                call_id: id.to_owned(),
                reason: reason.clone(),
            }));
        }
        self.emit_completed(ctx, name, id, Err(error));
    }

    /// Closes a call whose future was dropped before it finished (its caller was
    /// cancelled or ended), with the terminal event a cancelled model call gets.
    /// The call may have changed state before it was cut off.
    pub fn report_cancelled_call(
        &self,
        ctx: &ToolExecutionContext,
        name: &str,
        id: &str,
        reason: &str,
    ) {
        self.event_bus.emit(Event::new(ToolEvent::ToolCompleted {
            tool_name: name.to_owned(),
            call_id: id.to_owned(),
            is_error: true,
            output: Some(reason.to_owned()),
            detail: None,
            run_id: Some(ctx.run_id.clone()),
            parent_call_id: ctx.parent_call_id.clone(),
        }));
    }

    /// Validate without executing or requesting approval. No ToolStarted is emitted.
    ///
    /// # Errors
    /// Returns UnknownTool or InvalidArgs for invalid calls.
    pub fn validate_call(
        self: &Arc<Self>,
        ctx: ToolExecutionContext,
        name: String,
        id: String,
        args: serde_json::Value,
    ) -> Result<ValidatedToolCall, ToolError> {
        let registered = self
            .tools
            .get(name.as_str())
            .ok_or_else(|| ToolError::UnknownTool { name: name.clone() })?;
        let mut args = args;
        crate::path_args::canonicalize_path_aliases(&name, &mut args)?;
        let route = self.route(&name, &registered.tool.permissions(), &ctx);
        let args = match route {
            Route::Core => self.scoped_args(&name, args),
            Route::Remote | Route::Refused(_) => self.normalize_args(&name, args),
        };
        schema::validate_args(&registered.validator, &args)?;
        if let Route::Refused(reason) = &route {
            return Err(ToolError::ExecutionDenied {
                tool_name: name,
                reason: reason.clone(),
                guidance: None,
            });
        }
        if route == Route::Core {
            self.validate_workspace_args(&name, &args, registered.tool.permissions())?;
        }
        let mut action = resolve(
            self.policy
                .classify(&name, &capabilities_of(&registered.tool.permissions())),
            self.policy.mode(),
        );
        if route == Route::Remote {
            action = remote::action(action);
        }
        Ok(ValidatedToolCall {
            executor: Arc::clone(self),
            ctx: ToolExecutionContext {
                call_id: Some(id.clone()),
                web_destination_checks: DestinationChecks::Enforced,
                ..ctx
            },
            name,
            id,
            args,
            action,
            search_provider: None,
        })
    }
}

impl ValidatedToolCall {
    /// What the executor's own policy decides for this call before any approval.
    /// `Deny` and `AskFirst` need a user decision the caller may not want to request.
    pub const fn action(&self) -> Action {
        self.action
    }

    /// Consume a call after the runtime has resolved all scope and approval layers.
    pub fn scope_approved(mut self) -> PreparedToolCall {
        self.action = Action::Proceed;
        PreparedToolCall(self)
    }

    /// Resolve only pre-execution gates. AskOnFailure deliberately remains post-hoc.
    /// Approval IDs are run-scoped; cancelling this future never executes the tool.
    ///
    /// # Errors
    /// Returns ExecutionDenied on denial, timeout, or a missing approval gate.
    pub async fn authorize(mut self) -> Result<PreparedToolCall, ToolError> {
        let reason = match self.action {
            Action::Proceed | Action::AskOnFailure => None,
            Action::Deny => Some("policy により拒否されました"),
            Action::AskFirst => match &self.executor.gate {
                None => Some("承認ゲートが未設定のため拒否されました"),
                Some(gate) => match gate
                    .request_for(sandbox::approval::ApprovalRequest {
                        kind: sandbox::approval::ApprovalWaitKind::Prepared,
                        run_id: &self.ctx.run_id,
                        thread_id: self.ctx.thread_id.as_deref(),
                        tool_name: &self.name,
                        call_id: &self.id,
                        input: Some(self.args.clone()),
                    })
                    .await
                {
                    ApprovalOutcome::Approved => {
                        self.action = Action::Proceed;
                        None
                    }
                    ApprovalOutcome::Denied | ApprovalOutcome::Cancelled => {
                        Some("承認要求が拒否されました")
                    }
                    ApprovalOutcome::TimedOut => Some("承認応答がタイムアウトしました"),
                    ApprovalOutcome::Shutdown(shutdown) => return Err(shutdown.into()),
                },
            },
        };
        if let Some(reason) = reason {
            return Err(ToolError::ExecutionDenied {
                tool_name: self.name,
                reason: reason.into(),
                guidance: None,
            });
        }
        Ok(PreparedToolCall(self))
    }
}

impl PreparedToolCall {
    /// Bind a reviewed upload's destination without changing tool arguments.
    pub fn with_browser_upload_approval(mut self, approval: BrowserUploadApproval) -> Self {
        self.0.ctx.browser_upload_approval = Some(Arc::new(approval));
        self
    }

    /// Which destinations this `web_fetch` or `web_search` call refuses, chosen by the
    /// caller that approved it. Ignored for other tools and for a confined executor.
    #[must_use]
    pub fn with_web_destination_checks(mut self, checks: DestinationChecks) -> Self {
        self.0.ctx.web_destination_checks = checks;
        self
    }

    /// The schema-validated arguments with aliases and optional nulls already
    /// normalized by this call's executor.
    pub fn normalized_args(&self) -> &serde_json::Value {
        &self.0.args
    }

    /// Bind a run-local search capability without replacing registered tool policy,
    /// schema, origin, events, or output limiting.
    #[must_use]
    pub fn with_search_provider(
        mut self,
        provider: Arc<dyn crate::search::SearchProvider>,
    ) -> Self {
        self.0.search_provider = Some(provider);
        self
    }

    /// Execute once, preserving executor events, sanitation and AskOnFailure retries.
    ///
    /// # Errors
    /// Returns the underlying tool execution error.
    pub async fn execute(self) -> Result<ToolResult, ToolError> {
        let call = self.0;
        call.executor
            .execute_inner(
                &call.ctx,
                &call.name,
                &call.id,
                call.args,
                Some(call.action),
                call.search_provider.as_deref(),
            )
            .await
    }
}

#[cfg(test)]
mod rework_tests {
    use super::*;
    use event_bus::EventKind;
    use sandbox::{ApprovalMode, PolicyDecision};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct Fails(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl Tool for Fails {
        fn name(&self) -> &'static str {
            "read"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn permissions(&self) -> Permissions {
            Permissions::read_only()
        }
        async fn execute(&self, _: serde_json::Value) -> Result<ToolResult, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::error("retryable"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn denial_preflight_is_silent_for_deny_and_timeout() {
        // Given: either unconditional denial or an unanswered AskFirst gate.
        for decision in [PolicyDecision::Deny, PolicyDecision::Ask] {
            let bus = Arc::new(EventBus::new(32));
            let mut events = bus.subscribe();
            let mut executor = ToolExecutor::new(bus.clone());
            executor
                .register(Arc::new(Fails(Arc::new(AtomicUsize::new(0)))))
                .expect("register");
            executor.set_policy(
                ApprovalPolicy::standard(ApprovalMode::OnRequest).with_override("read", decision),
            );
            executor.set_approval_gate(ApprovalGate::new(bus, Duration::from_millis(10)));
            // When: preflight resolves to a denial.
            let result = Arc::new(executor)
                .validate_call(
                    ToolExecutionContext {
                        run_id: "run".into(),
                        thread_id: None,
                        call_id: None,
                        ..Default::default()
                    },
                    "read".into(),
                    "id".into(),
                    serde_json::json!({}),
                )
                .expect("validate")
                .authorize()
                .await;
            assert!(result.is_err());
            // Terminal notifications are allowed, but preflight has no tool side effects.
            assert!(events.drain_pending_snapshot().iter().all(|event| matches!(
                event.kind,
                EventKind::Tool(
                    ToolEvent::ApprovalRequested { .. } | ToolEvent::ApprovalResolved { .. }
                )
            )));
        }
    }

    #[tokio::test]
    async fn duplicate_ids_in_same_and_different_runs_have_independent_failure_approvals() {
        // Given: three failed calls sharing a model call ID, two also sharing a run.
        let bus = Arc::new(EventBus::new(64));
        let mut events = bus.subscribe();
        let count = Arc::new(AtomicUsize::new(0));
        let mut executor = ToolExecutor::new(bus.clone());
        executor
            .register(Arc::new(Fails(count.clone())))
            .expect("register");
        executor.set_policy(
            ApprovalPolicy::standard(ApprovalMode::OnFailure)
                .with_override("read", PolicyDecision::Ask),
        );
        executor.set_approval_gate(ApprovalGate::new(bus.clone(), Duration::from_secs(2)));
        let executor = Arc::new(executor);
        let mut tasks = tokio::task::JoinSet::new();
        for run in ["run-a", "run-a", "run-b"] {
            let prepared = executor
                .validate_call(
                    ToolExecutionContext {
                        run_id: run.into(),
                        thread_id: None,
                        call_id: None,
                        ..Default::default()
                    },
                    "read".into(),
                    "duplicate".into(),
                    serde_json::json!({}),
                )
                .expect("validate")
                .authorize()
                .await
                .expect("prepare");
            tasks.spawn(prepared.execute());
        }
        // When: approve one request and deny the remaining requests.
        let mut ids = Vec::new();
        while ids.len() < 3 {
            if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) =
                events.recv().await.expect("event").kind
            {
                ids.push(call_id);
            }
        }
        for (index, call_id) in ids.iter().enumerate() {
            sandbox::approval::ApprovalRegistry::for_bus(&bus)
                .resolve_presented(
                    &(call_id.clone()),
                    index == 0,
                    sandbox::approval::ApprovalProvenance::CLI,
                )
                .expect("resolve live approval");
        }
        while let Some(result) = tasks.join_next().await {
            result.expect("join").expect("tool");
        }
        // Then: exactly one retry, with distinct approval correlation IDs.
        assert_eq!(count.load(Ordering::SeqCst), 4);
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 3);
    }
}

#[cfg(test)]
mod web_call_tests {
    use super::*;
    use event_bus::{EventKind, EventReceiver};
    use sandbox::{ApprovalMode, PolicyDecision};
    use std::sync::Mutex;
    use std::time::Duration;

    type Seen = Arc<Mutex<Vec<(&'static str, DestinationChecks, bool)>>>;

    /// Records the call context it runs with; `fail` makes every run an error result.
    struct Records {
        name: &'static str,
        fail: bool,
        seen: Seen,
    }
    #[async_trait::async_trait]
    impl Tool for Records {
        fn name(&self) -> &'static str {
            self.name
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn permissions(&self) -> Permissions {
            Permissions::network()
        }
        async fn execute(&self, _: serde_json::Value) -> Result<ToolResult, ToolError> {
            unreachable!("the executor passes a context")
        }
        async fn execute_with_context(
            &self,
            ctx: &ToolExecutionContext,
            _: serde_json::Value,
        ) -> Result<ToolResult, ToolError> {
            self.seen.lock().unwrap().push((
                self.name,
                ctx.web_destination_checks,
                ctx.host_access_denied,
            ));
            Ok(if self.fail {
                ToolResult::error("retryable")
            } else {
                ToolResult::success("ok")
            })
        }
    }

    const NAMES: [&str; 3] = ["web_fetch", "web_search", "probe"];

    fn fixture(
        fail: bool,
        policy: Option<ApprovalPolicy>,
    ) -> (ToolExecutor, Seen, Arc<EventBus>, EventReceiver) {
        let bus = Arc::new(EventBus::new(64));
        let events = bus.subscribe();
        let seen = Seen::default();
        let mut executor = ToolExecutor::new(bus.clone());
        for name in NAMES {
            executor
                .register(Arc::new(Records {
                    name,
                    fail,
                    seen: seen.clone(),
                }))
                .expect("register");
        }
        if let Some(policy) = policy {
            executor.set_policy(policy);
        }
        executor.set_approval_gate(ApprovalGate::new(bus.clone(), Duration::from_secs(300)));
        (executor, seen, bus, events)
    }

    /// A caller that claims the relaxed values itself.
    fn claiming_ctx() -> ToolExecutionContext {
        ToolExecutionContext {
            run_id: "run".into(),
            web_destination_checks: DestinationChecks::LimitsOnly,
            host_access_denied: true,
            ..Default::default()
        }
    }

    fn prepared(executor: &Arc<ToolExecutor>, name: &str) -> PreparedToolCall {
        executor
            .validate_call(
                claiming_ctx(),
                name.into(),
                name.into(),
                serde_json::json!({}),
            )
            .expect("validate")
            .scope_approved()
    }

    fn take(seen: &Seen) -> Vec<(&'static str, DestinationChecks, bool)> {
        std::mem::take(&mut seen.lock().unwrap())
    }

    #[tokio::test]
    async fn web_checks_and_confinement_are_set_per_call() {
        use DestinationChecks::{Enforced, LimitsOnly};
        let (executor, seen, _, _events) = fixture(false, None);
        let executor = Arc::new(executor);
        // Values a caller puts into the context never survive either entry point.
        for name in NAMES {
            executor
                .execute(&claiming_ctx(), name, name, serde_json::json!({}))
                .await
                .expect("execute");
            prepared(&executor, name).execute().await.expect("execute");
        }
        assert!(
            take(&seen)
                .iter()
                .all(|(_, checks, denied)| *checks == Enforced && !denied)
        );
        // Only the prepared call of a web tool can be relaxed.
        for name in NAMES {
            prepared(&executor, name)
                .with_web_destination_checks(LimitsOnly)
                .execute()
                .await
                .expect("execute");
        }
        assert_eq!(
            take(&seen),
            [
                ("web_fetch", LimitsOnly, false),
                ("web_search", LimitsOnly, false),
                ("probe", Enforced, false),
            ]
        );
        // A confined fork keeps every check, whatever the caller chose.
        let fork = executor.fork_with_run_tools([]).expect("fork");
        fork.deny_host_access();
        let fork = Arc::new(fork);
        for name in NAMES {
            prepared(&fork, name)
                .with_web_destination_checks(LimitsOnly)
                .execute()
                .await
                .expect("execute");
        }
        let confined = take(&seen);
        assert_eq!(confined.len(), 3);
        assert!(
            confined
                .iter()
                .all(|(_, checks, denied)| *checks == Enforced && *denied)
        );
    }

    #[tokio::test]
    async fn direct_calls_stay_enforced_through_approval_retry_and_deny() {
        for (mode, fail, runs) in [
            (ApprovalMode::OnRequest, false, 1),
            (ApprovalMode::OnFailure, true, 2),
        ] {
            let policy =
                ApprovalPolicy::standard(mode).with_override("web_fetch", PolicyDecision::Ask);
            let (executor, seen, bus, mut events) = fixture(fail, Some(policy));
            let executor = Arc::new(executor);
            let call = tokio::spawn(async move {
                executor
                    .execute(&claiming_ctx(), "web_fetch", "call", serde_json::json!({}))
                    .await
            });
            let approval = loop {
                if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) =
                    events.recv().await.expect("event").kind
                {
                    break call_id;
                }
            };
            sandbox::approval::ApprovalRegistry::for_bus(&bus)
                .resolve_presented(&approval, true, sandbox::approval::ApprovalProvenance::CLI)
                .expect("resolve live approval");
            call.await.expect("join").expect("execute");
            assert_eq!(
                take(&seen),
                vec![("web_fetch", DestinationChecks::Enforced, false); runs]
            );
        }
        let (executor, seen, _, _events) = fixture(
            false,
            Some(
                ApprovalPolicy::standard(ApprovalMode::OnRequest)
                    .with_override("web_fetch", PolicyDecision::Deny),
            ),
        );
        let denied = Arc::new(executor);
        assert!(
            denied
                .validate_call(
                    claiming_ctx(),
                    "web_fetch".into(),
                    "call".into(),
                    serde_json::json!({}),
                )
                .expect("validate")
                .authorize()
                .await
                .is_err()
        );
        assert!(
            denied
                .execute(&claiming_ctx(), "web_fetch", "call", serde_json::json!({}))
                .await
                .is_err()
        );
        assert!(take(&seen).is_empty());
    }
}
