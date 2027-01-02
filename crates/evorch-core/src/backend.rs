//! One output boundary for Unix and Web. Both are the owner's own clients, so
//! replies, snapshots and events reach them as the host produced them: no
//! display-only masking is applied here. Masking belongs to adapters that a
//! third party can see.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use workbench_authority::IngressContext;
use workbench_host::{CommandHost, ingress::DeferredCommand, projection::Projection};
use workbench_protocol::namespaces::LifecycleReply;
use workbench_protocol::{
    envelope::*, errors::*, events::*, handshake::*, ids::*, wire::InstanceEpoch,
};
use workbench_web::{BackendSubscription, WebSession, WorkbenchBackend};

#[cfg(all(test, target_os = "linux"))]
mod attachment_measure;
mod endpoint;
#[cfg(test)]
mod web_ref_query_tests;
#[cfg(test)]
mod web_send_tests;
#[cfg(test)]
mod web_subscribe_tests;

pub struct HostBackend {
    pub host: Arc<Mutex<CommandHost>>,
    pub projection: Arc<Projection>,
    runtime: runtime::AgentRuntime,
    status: Arc<workbench_host::ingress::HostStatusProbe>,
    status_reader: Arc<StatusReader>,
    connections: Arc<workbench_host::connections::ConnectionHooks>,
    hello: ServerHello,
    closing: AtomicBool,
    unix_clients: AtomicU32,
    web_enabled: AtomicBool,
    management_advertised: AtomicBool,
    web_clients: Mutex<Option<workbench_web::ActivityObserver>>,
    web_deliveries: workbench_web::RestartTasks,
    endpoint: endpoint::Endpoint,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    update: std::sync::OnceLock<Arc<crate::restart::public::UpdateService>>,
    #[cfg(test)]
    pub(crate) blocking_hooks: Mutex<crate::blocking::testing::Hooks>,
}

#[derive(Default)]
struct StatusReader {
    db: Mutex<Option<storage::Database>>,
    opening: AtomicBool,
}
impl StatusReader {
    fn open(&self, runtime: &runtime::AgentRuntime) {
        if let Some(Ok(db)) = runtime.open_storage_reader() {
            *self.db.lock().unwrap() = Some(db);
        }
        self.opening.store(false, Ordering::SeqCst);
    }
}

pub(crate) struct ConnectedClient<'a>(&'a HostBackend);
impl Drop for ConnectedClient<'_> {
    fn drop(&mut self) {
        self.0.unix_clients.fetch_sub(1, Ordering::SeqCst);
    }
}
pub fn error(code: ErrorCode, message: &str) -> WorkbenchError {
    WorkbenchError::new(code, message, RetryAdvice::Never)
}

impl HostBackend {
    pub(crate) fn web_delivery_activity(&self) -> workbench_web::ActivityObserver {
        self.web_deliveries.activity()
    }
    pub(crate) fn web_delivery_busy(&self) -> bool {
        let (active, unconfirmed, _) = self.web_deliveries.activity().snapshot();
        active != 0 || unconfirmed
    }
    pub fn new(host: Arc<Mutex<CommandHost>>, identity: String) -> Self {
        let (projection, connections, runtime, status) = {
            let host = host.lock().unwrap();
            (
                host.projection().clone(),
                host.connections(),
                host.service().runtime().clone(),
                host.status_probe(),
            )
        };
        let mut capabilities = Capability::IMPLEMENTED.to_vec();
        if runtime.setup_workspace().is_some() {
            capabilities.push(Capability::SetupAssistant);
        }
        if host.lock().unwrap().federation_accepts() {
            capabilities.push(Capability::Federation);
        }
        let status_reader = Arc::new(StatusReader::default());
        status_reader.open(&runtime);
        Self {
            host,
            projection,
            runtime,
            status,
            status_reader,
            connections,
            closing: AtomicBool::new(false),
            unix_clients: AtomicU32::new(0),
            web_enabled: AtomicBool::new(false),
            management_advertised: AtomicBool::new(false),
            web_clients: Mutex::new(None),
            web_deliveries: Default::default(),
            endpoint: Default::default(),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            update: Default::default(),
            #[cfg(test)]
            blocking_hooks: Default::default(),
            hello: ServerHello {
                protocol_version: ProtocolVersion::CURRENT,
                capabilities,
                server_build: BuildInfo {
                    name: "evorch-core".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    revision: None,
                },
                core: CoreIdentity::new(identity).expect("sha256 identity"),
                instance_epoch: InstanceEpoch((uuid::Uuid::new_v4().as_u128() as u64).max(1)),
                limits: WireLimits::default(),
                status: CoreStatus {
                    tool_sandbox: workbench_host::queries::tool_sandbox(),
                    state: CoreState::Ready,
                    retention_reasons: Vec::new(),
                    running: ActivityCounts::default(),
                },
            },
        }
    }
    pub fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        {
            if let Some(update) = self.update.get() {
                update.cancel();
            }
        }
        self.endpoint.stop();
    }
    /// Registered once by the restart composition; absent where restart is not installed.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn install_update(&self, service: Arc<crate::restart::public::UpdateService>) {
        let _ = self.update.set(service);
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn update_installed(&self) -> bool {
        self.update.get().is_some()
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn with_cold_startup_fence(self) -> Self {
        self.closing.store(true, Ordering::SeqCst);
        self
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn finish_cold_startup(&self) {
        self.closing.store(false, Ordering::SeqCst);
    }
    /// Publishes the current epoch and keeps the record on the latest epoch
    /// until [`Self::close`].
    pub fn publish_endpoint(&self, instance: Arc<core_instance::Instance>) -> std::io::Result<()> {
        let mut epochs = self.projection.epoch_changes();
        let epoch = *epochs.borrow_and_update();
        instance.publish(epoch)?;
        self.endpoint.start(instance, epochs, epoch);
        Ok(())
    }
    pub fn republish_endpoint(&self, instance: Arc<core_instance::Instance>, published: u64) {
        self.endpoint
            .start(instance, self.projection.epoch_changes(), published);
    }
    pub fn endpoint_published(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.endpoint.published()
    }
    pub fn set_web_enabled(&self, enabled: bool) {
        self.web_enabled.store(enabled, Ordering::SeqCst);
    }
    /// Offer `safe_restart.v1` in the hello. Only `admin_composition::capability`
    /// calls this; the capability is still withheld until the admin service's
    /// publication switch is on, and `server_hello` withholds it from non-local peers.
    pub(crate) fn advertise_management(&self) {
        self.management_advertised.store(true, Ordering::SeqCst);
    }
    fn management_published(&self) -> bool {
        self.management_advertised.load(Ordering::SeqCst) && self.status.management_enabled()
    }
    pub(crate) fn track_web_clients(&self, clients: workbench_web::ActivityObserver) {
        *self.web_clients.lock().unwrap() = Some(clients);
    }
    /// The web listener was stopped: no connection census is left to count.
    pub(crate) fn untrack_web_clients(&self) {
        *self.web_clients.lock().unwrap() = None;
    }
    pub(crate) fn connected(&self) -> ConnectedClient<'_> {
        self.unix_clients.fetch_add(1, Ordering::SeqCst);
        ConnectedClient(self)
    }
    /// The handshake of `client` was accepted: its connection is open until the
    /// guard is dropped, whatever ends it, and the areas that started work for
    /// the client hear of it then.
    pub(crate) fn client_connection(
        &self,
        client: ClientId,
    ) -> workbench_host::connections::ClientConnection {
        self.connections.open(client)
    }
    /// `grace` is read by the caller: it may already hold the host lock.
    fn transport_status(
        &self,
        mut status: CoreStatus,
        grace: workbench_host::areas::browser::RendererReconnectGrace,
        invocations: usize,
    ) -> CoreStatus {
        let web = self.web_clients.lock().unwrap();
        let web_count = web.as_ref().map_or(0, |clients| {
            u32::try_from(clients.snapshot().0).unwrap_or(u32::MAX)
        });
        status.running.clients = self
            .unix_clients
            .load(Ordering::SeqCst)
            .saturating_add(web_count);
        let pending_reindex = self.pending_reindex().unwrap_or(true);
        for (retain, reason) in [
            (pending_reindex, RetentionReason::PendingReindex),
            (
                status.running.clients > 0,
                RetentionReason::ConnectedClients,
            ),
            (
                // Only legacy callers without a live connection census retain
                // an enabled listener. Production counts actual Web clients.
                web.is_none() && self.web_enabled.load(Ordering::SeqCst),
                RetentionReason::WebServing,
            ),
            (status.running.turns > 0, RetentionReason::ActiveTurn),
            (invocations > 0, RetentionReason::CliInvocation),
            (
                // Only the browser leaf's own deadline: not a client, not work.
                crate::lifecycle::renderer_grace_running(grace),
                RetentionReason::RendererReconnectGrace,
            ),
        ] {
            if retain && !status.retention_reasons.contains(&reason) {
                status.retention_reasons.push(reason);
            }
        }
        if self.closing.load(Ordering::SeqCst) {
            status.state = CoreState::Draining;
        }
        status
    }
    // Neither the host mutex nor the shared reader: both wait behind a projection refresh.
    fn pending_reindex(&self) -> Option<bool> {
        if !self.runtime.has_run_store() {
            return Some(false);
        }
        if let Some(db) = self.status_reader.db.lock().unwrap().as_ref() {
            return db.has_pending_reindex().ok();
        }
        if !self.status_reader.opening.swap(true, Ordering::SeqCst) {
            let reader = Arc::clone(&self.status_reader);
            let runtime = self.runtime.clone();
            std::thread::spawn(move || reader.open(&runtime));
        }
        None
    }
    pub fn instance_epoch(&self) -> u64 {
        self.projection.instance_epoch().0
    }
    pub fn identity(&self) -> &str {
        self.hello.core.as_str()
    }
    pub(crate) fn core_identity(&self) -> &workbench_protocol::ids::CoreIdentity {
        &self.hello.core
    }
    pub(crate) fn wire_limits(&self) -> &WireLimits {
        &self.hello.limits
    }
    pub fn hello(&self) -> ServerHello {
        let mut hello = self.hello.clone();
        hello.instance_epoch = self.projection.instance_epoch();
        if self.management_published() {
            hello.capabilities.push(Capability::SafeRestart);
        }
        hello.status = self.transport_status(
            self.projection.cached_status(),
            self.status.renderer_reconnect_grace(),
            self.status.running_invocations(),
        );
        hello
    }
    /// Synchronous entry for Web and embedded callers, not Unix dispatch.
    pub fn request(
        &self,
        request: RequestEnvelope,
        provenance: impl Into<IngressContext>,
    ) -> ReplyEnvelope {
        self.raw_request(request, provenance.into())
    }
    /// Unix owns and awaits this job before dispatching the next request.
    /// Ping has no synchronous waits and stays on the connection task.
    pub(crate) async fn request_unix(
        self: &Arc<Self>,
        request: RequestEnvelope,
        context: IngressContext,
    ) -> Result<ReplyEnvelope, tokio::task::JoinError> {
        if matches!(request.body, RequestBody::Control(Control::Ping { .. })) {
            return Ok(self.request(request, context));
        }
        self.blocking(crate::blocking::Job::Request, move |backend| {
            backend.request(request, context)
        })
        .await
    }
    // HTTP checks the original correlation id before its final egress hook.
    fn raw_request(&self, request: RequestEnvelope, context: IngressContext) -> ReplyEnvelope {
        let id = request.request_id.clone();
        // Held until the reply is built.
        let mut deferred = None;
        let outcome = self
            .admit(&request.body, &context)
            .and_then(|admitted| match admitted {
                Admitted::Pong(nonce) => Ok(ReplyPayload::Pong { nonce }),
                Admitted::Go(provenance) => {
                    self.dispatch(request, provenance, &context, &mut deferred)
                }
            });
        ReplyEnvelope {
            request_id: id,
            result: match outcome {
                Ok(payload) => ReplyResult::Success(payload),
                Err(e) => ReplyResult::Error(e),
            },
        }
    }
    /// What a request must pass before the host is asked: none of it waits.
    fn admit(
        &self,
        body: &RequestBody,
        context: &IngressContext,
    ) -> Result<Admitted, WorkbenchError> {
        surface_gate(context, body)?;
        if let Some(action) = body.admin_action() {
            self.authorize_management(context, action)?;
            return Err(error(
                ErrorCode::UnsupportedCapability,
                "management facade not registered",
            ));
        }
        let provenance = context.provenance().clone();
        if self.closing.load(Ordering::SeqCst) {
            return Err(error(ErrorCode::Busy, "core is draining"));
        }
        body.validate(&self.hello.limits)?;
        if let RequestBody::Control(Control::Ping { nonce }) = body {
            return Ok(Admitted::Pong(*nonce));
        }
        Ok(Admitted::Go(provenance))
    }
    fn dispatch(
        &self,
        request: RequestEnvelope,
        provenance: Provenance,
        context: &IngressContext,
        deferred: &mut Option<DeferredCommand>,
    ) -> Result<ReplyPayload, WorkbenchError> {
        let RequestEnvelope {
            request_id,
            session_id,
            body,
        } = request;
        match body {
            RequestBody::Command(command) => {
                let (reply, job) = Self::run_command(
                    &self.host,
                    &session_id,
                    &request_id,
                    command,
                    provenance,
                    context,
                );
                *deferred = job;
                reply
            }
            RequestBody::Query(query) => {
                let host = self.host.lock().unwrap();
                // A thread search reads storage: prepare it under the lock,
                // release the lock, then run it. Provenance and validation
                // above and the transport's provenance are the same as for
                // every other query.
                if let Some(prepared) = host.prepare_thread_search(&query, &provenance) {
                    drop(host);
                    return prepared?.run().map(ReplyPayload::Query);
                }
                // So does a read that resolves report references: it reads artifact files.
                if let Some(prepared) = host.prepare_ref_query(&query, &provenance) {
                    drop(host);
                    return prepared?.run().map(ReplyPayload::Query);
                }
                // The transport's provenance, as for commands: never a surface
                // or owner the request body names.
                host.handle_verified_query(&session_id, &query, &provenance, Some(context))
                    .map(|reply| {
                        ReplyPayload::Query(match reply {
                            workbench_protocol::queries::QueryReply::Lifecycle(
                                LifecycleReply::CoreStatus(status),
                            ) => workbench_protocol::queries::QueryReply::Lifecycle(
                                LifecycleReply::CoreStatus(self.transport_status(
                                    status,
                                    host.renderer_reconnect_grace(),
                                    host.service().restart_gate().running_invocations(),
                                )),
                            ),
                            reply => reply,
                        })
                    })
            }
            RequestBody::Control(_) => Err(error(
                ErrorCode::InvalidRequest,
                "control requires connection scope",
            )),
        }
    }
    /// A command under the host mutex, then its deferred completion without it. Needs nothing but
    /// the host, so the Web path can run it whole on the blocking pool.
    fn run_command(
        host: &Arc<Mutex<CommandHost>>,
        session_id: &SessionId,
        id: &RequestId,
        command: workbench_protocol::commands::Command,
        provenance: Provenance,
        context: &IngressContext,
    ) -> (
        Result<ReplyPayload, WorkbenchError>,
        Option<DeferredCommand>,
    ) {
        let mut guard = host.lock().unwrap();
        // Reserving a NEW thread is not a claim. Existing owner rows,
        // including released rows, remain fenced; no automatic takeover.
        let (reply, archive_waiting) = guard.handle_verified_request_preparing_archive(
            session_id,
            id,
            command,
            provenance,
            Some(context),
        );
        drop(guard);
        let mut deferred = archive_waiting;
        let reply = if let Some(job) = &mut deferred {
            job.finish(host, reply)
        } else {
            reply
        };
        (reply.map(ReplyPayload::Command), deferred)
    }
    /// A read that resolves report references: prepared under the host mutex, run without it.
    fn run_ref_query(
        host: &Arc<Mutex<CommandHost>>,
        query: &workbench_protocol::queries::Query,
        provenance: &Provenance,
    ) -> Result<ReplyPayload, WorkbenchError> {
        // The guard ends with this statement, before any file is read.
        let prepared = host.lock().unwrap().prepare_ref_query(query, provenance);
        prepared
            .expect("only a reference read is run here")?
            .run()
            .map(ReplyPayload::Query)
    }
    /// A Web `SendChat` or `CreateExecution`, an attachment command, or a read that resolves report
    /// references. A send may wait for the sidebar lock, and the host mutex is held while it does;
    /// an attachment command and such a read touch files. Each runs on the blocking pool and is
    /// awaited here: never abandoned, never aborted. The checks before the host is asked wait for
    /// nothing and stay on the caller's task.
    /// A job that panics panics this task too, which the tracked task of the request reports
    /// exactly as a panic in the request did before.
    async fn send_on_blocking_pool(
        &self,
        request: RequestEnvelope,
        context: IngressContext,
    ) -> ReplyEnvelope {
        let id = request.request_id.clone();
        // Held until the reply is built, like in `raw_request`.
        let _deferred;
        let outcome = match self.admit(&request.body, &context) {
            Err(e) => Err(e),
            Ok(Admitted::Pong(nonce)) => Ok(ReplyPayload::Pong { nonce }),
            Ok(Admitted::Go(provenance)) => {
                let RequestEnvelope {
                    request_id,
                    session_id,
                    body,
                } = request;
                let host = self.host.clone();
                let job = tokio::task::spawn_blocking(move || match body {
                    RequestBody::Command(command) => Self::run_command(
                        &host,
                        &session_id,
                        &request_id,
                        command,
                        provenance,
                        &context,
                    ),
                    RequestBody::Query(query) => {
                        (Self::run_ref_query(&host, &query, &provenance), None)
                    }
                    RequestBody::Control(_) => unreachable!("a control is not sent here"),
                });
                match job.await {
                    Ok((outcome, job)) => {
                        _deferred = job;
                        outcome
                    }
                    Err(failure) if failure.is_panic() => {
                        std::panic::resume_unwind(failure.into_panic())
                    }
                    Err(failure) => panic!("the send job was cancelled: {failure}"),
                }
            }
        };
        ReplyEnvelope {
            request_id: id,
            result: match outcome {
                Ok(payload) => ReplyResult::Success(payload),
                Err(e) => ReplyResult::Error(e),
            },
        }
    }
    pub fn subscription(
        &self,
        subscribe: &Subscribe,
        context: &IngressContext,
    ) -> Result<workbench_host::subscriptions::Subscription, WorkbenchError> {
        self.check_subscription(subscribe, context)?;
        self.projection.subscribe_with_snapshot(subscribe)
    }
    /// The checks before a subscription's snapshot. None of them waits for a refresh.
    fn check_subscription(
        &self,
        subscribe: &Subscribe,
        context: &IngressContext,
    ) -> Result<(), WorkbenchError> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(error(ErrorCode::Busy, "core is draining"));
        }
        if subscribe.scope == workbench_protocol::events::SubscriptionScope::Management {
            self.authorize_management(
                context,
                workbench_protocol::namespaces::lifecycle::AdminAction::Status,
            )?;
            // The management stream is the core-status stream: it carries the
            // core state changes (including `Restarting`) and no thread, run or
            // project data, behind the same authorization as every management read.
        }
        Ok(())
    }
}
impl HostBackend {
    /// An update request is answered by the update service alone: it has no audited operation
    /// and no facade. `None` means the body is not an update request.
    async fn handle_update(
        &self,
        body: &RequestBody,
        context: &IngressContext,
    ) -> Option<Result<ReplyPayload, WorkbenchError>> {
        #[cfg_attr(
            not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
            allow(unused_imports)
        )]
        use workbench_protocol::{
            commands::{Command, CommandReply, CommandResult},
            namespaces::lifecycle::{
                LifecycleCommand, LifecycleQuery, LifecycleReply, LifecycleResult,
                update::{UpdateCommand, UpdateQuery},
            },
            queries::{Query, QueryReply},
        };
        let command = match body {
            RequestBody::Command(Command::Lifecycle(LifecycleCommand::Update(
                UpdateCommand::Prepare(prepare),
            ))) => Some(prepare),
            RequestBody::Query(Query::Lifecycle(LifecycleQuery::Update(UpdateQuery::Targets))) => {
                None
            }
            _ => return None,
        };
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        {
            let Some(update) = self.update.get() else {
                return Some(Err(error(
                    ErrorCode::UnsupportedCapability,
                    "update is not installed",
                )));
            };
            Some(match command {
                Some(prepare) => update
                    .prepare(context, prepare.clone())
                    .await
                    .map(|prepared| {
                        ReplyPayload::Command(CommandReply::with_result(CommandResult::Lifecycle(
                            LifecycleResult::UpdatePrepared(prepared),
                        )))
                    }),
                None => update.targets(context).await.map(|reply| {
                    ReplyPayload::Query(QueryReply::Lifecycle(LifecycleReply::Update(reply)))
                }),
            })
        }
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
        {
            let _ = (command, context);
            Some(Err(error(
                ErrorCode::UnsupportedCapability,
                "update requires Linux or macOS on Apple Silicon",
            )))
        }
    }
}
impl WorkbenchBackend for HostBackend {
    fn authorize_management(
        &self,
        context: &IngressContext,
        action: workbench_protocol::namespaces::lifecycle::AdminAction,
    ) -> Result<(), WorkbenchError> {
        if let Some(admin) = self.host.lock().unwrap().admin() {
            return admin.authorize(context, action);
        }
        context.authorize().map(|_| ()).map_err(|_| {
            error(
                ErrorCode::PermissionDenied,
                "verified human management authority required",
            )
        })
    }
    async fn drain_for_restart(&self) -> Result<(), WorkbenchError> {
        self.web_deliveries
            .drain()
            .await
            .map_err(|_| error(ErrorCode::Internal, "web delivery drain unconfirmed"))
    }
    async fn handle_request(
        &self,
        _: &WebSession,
        request: RequestEnvelope,
        provenance: IngressContext,
    ) -> ReplyEnvelope {
        if request.body.admin_action().is_none() {
            if is_user_send(&request.body)
                || is_attachment_command(&request.body)
                || is_ref_query(&request.body)
            {
                return self.send_on_blocking_pool(request, provenance).await;
            }
            return self.raw_request(request, provenance);
        }
        let request_id = request.request_id.clone();
        let result=async {
            surface_gate(&provenance, &request.body)?;
            let action=request.body.admin_action().unwrap();
            self.authorize_management(&provenance,action)?;
            request.body.validate(&self.hello.limits)?;
            if let Some(update) = self.handle_update(&request.body, &provenance).await {
                return update;
            }
            let admin={self.host.lock().unwrap().admin()}.ok_or_else(||error(ErrorCode::UnsupportedCapability,"management facade not registered"))?;
            match request.body {
                RequestBody::Command(workbench_protocol::commands::Command::Lifecycle(intent))=>{
                    let authorized=admin.authorize_request(provenance,intent)?;
                    let accepted=admin.submit(authorized)?.await.map_err(|_|error(ErrorCode::Internal,"management result unknown"))??;
                    Ok(ReplyPayload::Command(workbench_protocol::commands::CommandReply::with_result(workbench_protocol::commands::CommandResult::Lifecycle(workbench_protocol::namespaces::lifecycle::LifecycleResult::Accepted(accepted.into_receipt())))))
                },
                RequestBody::Query(workbench_protocol::queries::Query::Lifecycle(query))=>{
                    let authorized=admin.authorize_query(provenance,query)?;
                    let view=admin.query(authorized)?.await.map_err(|_|error(ErrorCode::Internal,"management view unavailable"))??;
                    view.validate(&self.hello.limits)?;
                    Ok(ReplyPayload::Query(workbench_protocol::queries::QueryReply::Lifecycle(view)))
                },
                _=>Err(error(ErrorCode::InvalidRequest,"unknown management request")),
            }
        }.await;
        ReplyEnvelope {
            request_id,
            result: match result {
                Ok(reply) => ReplyResult::Success(reply),
                Err(error) => ReplyResult::Error(error),
            },
        }
    }
    async fn subscribe(
        &self,
        _: ClientId,
        subscribe: Subscribe,
        context: IngressContext,
    ) -> Result<BackendSubscription, WorkbenchError> {
        self.check_subscription(&subscribe, &context)?;
        // The snapshot may wait for a model refresh, so it runs on the blocking pool.
        // The tracked task owns that job: a drain waits for it even when this future
        // is dropped, and a job that panicked leaves the drain unconfirmed.
        let projection = self.projection.clone();
        let start = self.blocking_start(crate::blocking::Job::Subscribe);
        let task = self
            .web_deliveries
            .spawn(async move {
                let job = start.spawn(move || projection.subscribe_with_snapshot(&subscribe));
                match job.await {
                    Ok(result) => result,
                    Err(failure) if failure.is_panic() => {
                        std::panic::resume_unwind(failure.into_panic())
                    }
                    Err(failure) => panic!("the subscribe job was cancelled: {failure}"),
                }
            })
            .map_err(|_| error(ErrorCode::Busy, "core is draining"))?;
        let mut subscription = match task.await {
            Ok(result) => result?,
            Err(failure) if failure.is_panic() => std::panic::resume_unwind(failure.into_panic()),
            Err(failure) => panic!("the subscribe task was cancelled: {failure}"),
        };
        let started = subscription.started.clone();
        let (tx, events) = tokio::sync::mpsc::channel(1);
        // Reserve capacity BEFORE reading: host queue retains a bounded terminal
        // slot and delivers ResyncRequired if this downstream is slow.
        self.web_deliveries.spawn(async move {
            loop {
                let Ok(permit) = tx.reserve().await else {
                    break;
                };
                let next =
                    tokio::select! { _ = tx.closed() => break, next = subscription.recv() => next };
                let Some(event) = next else {
                    break;
                };
                let terminal = event.event.ends_subscription();
                permit.send(event);
                if terminal {
                    break;
                }
            }
        }).map_err(|_| error(ErrorCode::Draining, "web delivery admission closed"))?;
        Ok(BackendSubscription { started, events })
    }
    async fn server_hello(&self, context: &IngressContext) -> Result<ServerHello, WorkbenchError> {
        let mut hello = self.hello();
        if !context.authority().is_verified_local() {
            hello.capabilities.retain(|c| c.name() != "safe_restart.v1");
        }
        Ok(hello)
    }
}

/// What passed the checks before the host: a ping is answered, anything else goes on.
enum Admitted {
    Pong(workbench_protocol::wire::Nonce),
    Go(Provenance),
}

/// The commands that take the sidebar lock with a wait of their own (`SendChat`, `CreateExecution`).
fn is_user_send(body: &RequestBody) -> bool {
    use workbench_protocol::{commands::Command, namespaces::ConversationCommand};
    matches!(
        body,
        RequestBody::Command(Command::Conversation(
            ConversationCommand::SendChat(_) | ConversationCommand::CreateExecution(_)
        ))
    )
}

/// The uploads of attachments, which read, hash and sync files.
fn is_attachment_command(body: &RequestBody) -> bool {
    use workbench_protocol::{commands::Command, namespaces::ConversationCommand};
    matches!(
        body,
        RequestBody::Command(Command::Conversation(
            ConversationCommand::BeginAttachment { .. }
                | ConversationCommand::AppendAttachment { .. }
                | ConversationCommand::FinishAttachment { .. }
                | ConversationCommand::DiscardAttachment { .. }
        ))
    )
}

/// The reads that resolve report references (see `CommandHost::prepare_ref_query`).
fn is_ref_query(body: &RequestBody) -> bool {
    use workbench_protocol::{
        namespaces::{LanesQuery, QuestionsQuery},
        queries::Query,
    };
    matches!(
        body,
        RequestBody::Query(
            Query::Lanes(LanesQuery::GetLane { .. })
                | Query::Questions(QuestionsQuery::GetQuestionGroupContext(_))
        )
    )
}

/// A relay that declared the federation surface may send only federation traffic, and the
/// federation namespace is open to nothing else. The surface is self-declared like the others:
/// this keeps an ordinary client from federation operations and a relay from everything else.
fn surface_gate(
    context: &IngressContext,
    body: &RequestBody,
) -> Result<(), workbench_protocol::errors::WorkbenchError> {
    let relay = context.provenance().surface == workbench_protocol::envelope::Surface::Federation;
    if relay && !body.allowed_on_federation_surface() {
        return Err(error(
            ErrorCode::PermissionDenied,
            "federation_surface_restricted",
        ));
    }
    if !relay && body.is_federation() {
        return Err(error(
            ErrorCode::PermissionDenied,
            "federation_surface_required",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};
    use workbench_protocol::namespaces::LifecycleQuery;

    #[tokio::test]
    async fn status_tracks_connection_lifetimes_and_web_without_browser_clients() {
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
        let mut boot = BootstrappedHost::open(BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        })
        .await
        .unwrap();
        let backend = HostBackend::new(boot.host.clone(), "core-status".into());
        assert_eq!(backend.hello().status.running.clients, 0);
        let a = backend.connected();
        let b = backend.connected();
        backend.set_web_enabled(true);
        let status = backend.hello().status;
        assert_eq!(status.running.clients, 2);
        assert!(
            status
                .retention_reasons
                .contains(&RetentionReason::ConnectedClients)
        );
        assert!(
            status
                .retention_reasons
                .contains(&RetentionReason::WebServing)
        );
        let response = backend.request(
            RequestEnvelope {
                request_id: RequestId::new("status").unwrap(),
                session_id: SessionId::new("session").unwrap(),
                body: RequestBody::Query(workbench_protocol::queries::Query::Lifecycle(
                    LifecycleQuery::GetCoreStatus,
                )),
            },
            Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
        );
        let ReplyResult::Success(ReplyPayload::Query(
            workbench_protocol::queries::QueryReply::Lifecycle(LifecycleReply::CoreStatus(queried)),
        )) = response.result
        else {
            panic!("expected status reply")
        };
        assert_eq!(queried, status);
        drop(a);
        assert_eq!(backend.hello().status.running.clients, 1);
        drop(b);
        let status = backend.hello().status;
        assert_eq!(status.running.clients, 0);
        assert!(
            !status
                .retention_reasons
                .contains(&RetentionReason::ConnectedClients)
        );
        assert!(
            status
                .retention_reasons
                .contains(&RetentionReason::WebServing)
        );
        backend.set_web_enabled(false);
        assert!(backend.hello().status.retention_reasons.is_empty());
        backend.close();
        assert_eq!(backend.hello().status.state, CoreState::Draining);
        boot.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn hello_waits_for_neither_the_host_lock_nor_the_shared_reader() {
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
        let mut boot = BootstrappedHost::open(BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        })
        .await
        .unwrap();
        let backend = HostBackend::new(boot.host.clone(), "core-hello".into());
        let expected = backend.hello();
        let host = backend.host.lock().unwrap();
        let hello = backend
            .runtime
            .with_storage_reader(|_| {
                Ok(std::thread::scope(|scope| {
                    scope.spawn(|| backend.hello()).join().unwrap()
                }))
            })
            .unwrap()
            .unwrap();
        drop(host);
        assert_eq!(hello.status, expected.status);
        assert_eq!(hello.instance_epoch, expected.instance_epoch);
        assert_eq!(hello.capabilities, expected.capabilities);
        boot.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn hello_without_its_own_reader_retains_instead_of_using_the_shared_reader() {
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
        let mut boot = BootstrappedHost::open(BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        })
        .await
        .unwrap();
        let backend = HostBackend::new(boot.host.clone(), "core-hello".into());
        assert!(
            !backend
                .hello()
                .status
                .retention_reasons
                .contains(&RetentionReason::PendingReindex)
        );
        *backend.status_reader.db.lock().unwrap() = None;
        backend.status_reader.opening.store(true, Ordering::SeqCst);
        let hello = backend
            .runtime
            .with_storage_reader(|_| {
                Ok(std::thread::scope(|scope| {
                    scope.spawn(|| backend.hello()).join().unwrap()
                }))
            })
            .unwrap()
            .unwrap();
        assert!(
            hello
                .status
                .retention_reasons
                .contains(&RetentionReason::PendingReindex)
        );
        backend.status_reader.open(&backend.runtime);
        assert!(
            !backend
                .hello()
                .status
                .retention_reasons
                .contains(&RetentionReason::PendingReindex)
        );
        boot.shutdown().await.unwrap();
    }
}
