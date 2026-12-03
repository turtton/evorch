//! The provider client of the `agent-sdk` backend of `anthropic-subscription`
//! (ADR 0048). It serves one host inference step per request from the run's
//! resident Claude Agent SDK session and never executes a tool: a batch of calls is
//! handed to the host as one finished assistant message, the SDK stays blocked on
//! them, and each result is given back only when the host asks for its next
//! inference.

use std::{
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::SystemTime,
};

use async_trait::async_trait;
use event_bus::EventBus;
use futures_util::StreamExt;
use tokio::sync::mpsc;

use super::{
    bundle::BridgeBundle,
    convert::{self, HostResult, Input, WindowSeen},
    hub::{self, Reservation, RunSession, Taken, WorkDir},
    protocol::BridgeFrame,
    session::{BridgeConfig, BridgeError, BridgeSession, LoopbackUpstream},
};
use crate::{
    ChatRequest, ChatResponse, ContentBlock, ProviderAuth, ProviderCapabilities, ProviderClient,
    ProviderError, Role, StreamEvent, observe::AttemptObserver, stream::DeltaStream,
};

const PROVIDER_LABEL: &str = "claude";
const PROTOCOL_LABEL: &str = "claude-agent-sdk";

/// What a profile selects: which bundle runs, and the offline upstream it talks to.
/// Neither names a real service: the upstream must be a loopback address.
#[derive(Debug, Clone)]
pub struct SdkSettings {
    pub profile: String,
    pub models: Vec<String>,
    pub bundle_dir: PathBuf,
    pub upstream_addr: SocketAddr,
    pub upstream_ca: PathBuf,
}

pub struct ClaudeAgentSdkClient {
    settings: SdkSettings,
    event_bus: Option<Arc<EventBus>>,
}

impl ClaudeAgentSdkClient {
    /// Builds the client without starting anything: no process exists until an
    /// agent request of a run needs one.
    pub fn new(settings: SdkSettings, event_bus: Option<Arc<EventBus>>) -> Self {
        Self {
            settings,
            event_bus,
        }
    }

    fn open_bundle(&self) -> Result<(BridgeBundle, LoopbackUpstream), ProviderError> {
        let bundle = BridgeBundle::open_trusted(&self.settings.bundle_dir)
            .map_err(|error| unavailable(format!("the bundle is refused: {error}")))?;
        let upstream = LoopbackUpstream::new(
            self.settings.upstream_addr,
            self.settings.upstream_ca.clone(),
        )
        .map_err(|error| unavailable(error.to_string()))?;
        Ok((bundle, upstream))
    }

    fn validate(request: &ChatRequest) -> Result<String, ProviderError> {
        let Some(observation) = &request.observation else {
            return Err(unavailable("a request needs the run it belongs to"));
        };
        if observation.purpose != event_bus::RequestPurpose::Agent {
            return Err(unavailable(format!(
                "it serves a run's own inference only, not {} requests",
                observation.purpose.as_str()
            )));
        }
        if request.output_schema.is_some()
            || request.service_tier.is_some()
            || request.access_program.is_some()
            || request.tool_choice.is_some()
        {
            return Err(unavailable(
                "structured output, service tiers, access programs and tool-choice limits cannot be honoured",
            ));
        }
        Ok(observation.run_id.clone())
    }
}

fn unavailable(detail: impl std::fmt::Display) -> ProviderError {
    ProviderError::Request(format!("Claude Agent SDK backend: {detail}"))
}

#[async_trait]
impl ProviderClient for ClaudeAgentSdkClient {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: true,
            tool_use: true,
            reasoning: true,
        }
    }

    /// A step already reached the SDK once the stream starts, and the SDK has its own
    /// notion of failure: a second attempt here would repeat a send that may have
    /// had effects. Failures go to routing as they are.
    fn retry_policy(&self) -> crate::RetryPolicy {
        crate::RetryPolicy::no_retry()
    }

    /// The configured models, after checking that the bundle and the upstream are
    /// acceptable. Nothing is started and nothing leaves the machine: a profile whose
    /// bundle is refused is unavailable, and the other profiles are unaffected.
    async fn list_models(
        &self,
        _auth: &ProviderAuth,
    ) -> Result<Option<Vec<String>>, ProviderError> {
        self.open_bundle()?;
        if hub::host_services().is_none() {
            return Err(unavailable(
                "the core has not installed its process ledger and session directory",
            ));
        }
        Ok(Some(self.settings.models.clone()))
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        let mut stream = self.stream(auth, request).await?;
        while let Some(event) = stream.next().await {
            if let StreamEvent::Completed { response } = event? {
                return Ok(response);
            }
        }
        Err(unavailable("the step ended without a response"))
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        let run_id = Self::validate(request)?;
        let (reservation, taken) = hub::take(&run_id).map_err(unavailable)?;
        let step = Step {
            settings: self.settings.clone(),
            run_id,
            model: request.model.clone(),
            system: convert::system_text(&request.messages),
            tools: request.tools.clone(),
            messages: request
                .messages
                .iter()
                .filter(|message| message.role != Role::System)
                .cloned()
                .collect(),
        };
        let observer = AttemptObserver::new(
            self.event_bus.clone(),
            PROVIDER_LABEL,
            Some(self.settings.profile.clone()),
            PROTOCOL_LABEL,
            request.model.clone(),
            true,
            request.observation.clone(),
        );
        let (tx, rx) = mpsc::channel(64);
        let task = tokio::spawn(drive(step, reservation, taken, observer, tx));
        Ok(Box::pin(TaskStream { rx, task }))
    }
}

/// The events of a step. Dropping it abandons the step and, with it, the session.
struct TaskStream {
    rx: mpsc::Receiver<Result<StreamEvent, ProviderError>>,
    task: tokio::task::JoinHandle<()>,
}

impl futures_core::Stream for TaskStream {
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(context)
    }
}

impl Drop for TaskStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Step {
    settings: SdkSettings,
    run_id: String,
    model: String,
    system: String,
    tools: Vec<crate::ToolSpec>,
    /// The conversation without the instructions.
    messages: Vec<crate::Message>,
}

async fn drive(
    step: Step,
    reservation: Reservation,
    taken: Taken,
    mut observer: AttemptObserver,
    tx: mpsc::Sender<Result<StreamEvent, ProviderError>>,
) {
    observer.emit_started();
    match run_step(&step, taken, &mut observer, &tx).await {
        Ok((session, response)) => {
            if !response.usage_reported {
                observer.mark_usage_missing();
            }
            observer.emit_completed(&response.usage, response.finish_reason.clone());
            // Idle again before the host sees the response, so its next request
            // finds the session in its place.
            reservation.put(session);
            let _ = tx.send(Ok(StreamEvent::Completed { response })).await;
        }
        Err(error) => {
            observer.emit_failed(&error);
            drop(reservation);
            let _ = tx.send(Err(error)).await;
        }
    }
}

async fn run_step(
    step: &Step,
    taken: Taken,
    observer: &mut AttemptObserver,
    tx: &mpsc::Sender<Result<StreamEvent, ProviderError>>,
) -> Result<(Box<RunSession>, ChatResponse), ProviderError> {
    let catalog = convert::catalog_of(&step.tools);
    let catalog_digest = convert::digest(&[&serde_json::to_string(&catalog).unwrap_or_default()]);
    if step.system.trim().is_empty() {
        return Err(unavailable("the request carries no instructions"));
    }
    let system_digest = convert::digest(&[&step.system]);
    let conversation: Vec<&crate::Message> = step.messages.iter().collect();
    let mut session = match taken {
        Taken::Session(session) => session,
        Taken::Absent => {
            if conversation
                .iter()
                .any(|message| message.role != Role::User || has_tool_result(message))
            {
                return Err(unavailable(
                    "this run has history but no session (it was interrupted or restored); a \
                     session cannot be resumed or reseeded in this build",
                ));
            }
            // Refuse input that cannot be delivered before anything is started.
            convert::plan(&conversation, &[], &[])?;
            start_session(step, catalog, &catalog_digest, &system_digest).await?
        }
    };
    if session.profile != step.settings.profile
        || session.model != step.model
        || session.system_digest != system_digest
        || session.catalog_digest != catalog_digest
    {
        return Err(unavailable(
            "the profile, model, instructions or tool catalog changed under a live session; it \
             cannot be reseeded in this build",
        ));
    }
    let plan = convert::plan(&conversation, &session.history, &session.pending)?;
    let mut outstanding = Vec::new();
    match plan.input {
        Input::Turn(text) => {
            session.turns += 1;
            let turn_id = format!("t{}", session.turns);
            session
                .bridge()
                .send_turn(&turn_id, &text)
                .await
                .map_err(bridge_error)?;
        }
        Input::Results(results) => outstanding = results,
    }
    session.pending.clear();
    let done = pump(session.bridge(), outstanding, observer, tx).await?;
    session.history.extend(plan.consumed);
    session.history.push(convert::shape(&done.response.message));
    session.pending = done.calls;
    Ok((session, done.response))
}

fn has_tool_result(message: &crate::Message) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

async fn start_session(
    step: &Step,
    catalog: Vec<super::protocol::CatalogTool>,
    catalog_digest: &str,
    system_digest: &str,
) -> Result<Box<RunSession>, ProviderError> {
    let host = hub::host_services().ok_or_else(|| {
        unavailable("the core has not installed its process ledger and session directory")
    })?;
    let bundle = BridgeBundle::open_trusted(&step.settings.bundle_dir)
        .map_err(|error| unavailable(format!("the bundle is refused: {error}")))?;
    let upstream = LoopbackUpstream::new(
        step.settings.upstream_addr,
        step.settings.upstream_ca.clone(),
    )
    .map_err(|error| unavailable(error.to_string()))?;
    // A short name keeps the relay's socket path inside the 108-byte limit.
    let name = &convert::digest(&[&step.run_id])[..12];
    let work_dir = host.work_root.join(name);
    create_session_dir(&host.work_root, &work_dir).map_err(|error| {
        unavailable(format!("the session directory cannot be created: {error}"))
    })?;
    let work = WorkDir(work_dir.clone());
    let config = BridgeConfig::offline(
        bundle,
        work_dir,
        step.model.clone(),
        step.system.clone(),
        catalog,
        host.ledger,
        upstream,
    );
    let bridge = BridgeSession::start(config).await.map_err(bridge_error)?;
    Ok(Box::new(RunSession::new(
        bridge,
        work,
        step.settings.profile.clone(),
        step.model.clone(),
        system_digest.to_owned(),
        catalog_digest.to_owned(),
    )))
}

fn create_session_dir(root: &std::path::Path, dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let private = |path: &std::path::Path| -> std::io::Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    };
    private(root)?;
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    private(dir)
}

struct Done {
    response: ChatResponse,
    calls: Vec<String>,
}

/// Reads frames until the host has what it asked for: the finished assistant
/// message of a tool batch, or of a turn once the SDK reported the turn over.
async fn pump(
    bridge: &mut BridgeSession,
    mut outstanding: Vec<HostResult>,
    observer: &mut AttemptObserver,
    tx: &mpsc::Sender<Result<StreamEvent, ProviderError>>,
) -> Result<Done, ProviderError> {
    let mut finished: Option<convert::Step> = None;
    let mut window: Option<WindowSeen> = None;
    loop {
        match bridge.next_frame().await.map_err(bridge_error)? {
            BridgeFrame::StreamEvent { event, .. } => {
                for delta in convert::deltas(&event) {
                    observer.note_delta(&delta);
                    let _ = tx.send(Ok(delta)).await;
                }
            }
            BridgeFrame::Completed {
                content,
                stop_reason,
                usage,
                ..
            } => {
                if finished.is_some() {
                    return Err(unavailable(
                        "the SDK ran an inference step the host did not ask for",
                    ));
                }
                if !outstanding.is_empty() {
                    return Err(unavailable(
                        "the SDK continued before every result had been delivered",
                    ));
                }
                let step = convert::step_from_completed(&content, stop_reason.as_deref(), &usage)?;
                if !step.calls.is_empty() {
                    return Ok(Done {
                        response: step.response,
                        calls: step.calls,
                    });
                }
                finished = Some(step);
            }
            BridgeFrame::ToolCall { call_id, .. } => {
                let Some(index) = outstanding.iter().position(|held| held.call_id == call_id)
                else {
                    return Err(unavailable(format!(
                        "the SDK called {call_id}, which the host has no result for"
                    )));
                };
                let result = outstanding.remove(index);
                bridge
                    .reply_tool(&result.call_id, result.content, result.is_error)
                    .await
                    .map_err(bridge_error)?;
            }
            BridgeFrame::TurnResult {
                is_error,
                api_error_status,
                error_text,
                ..
            } => {
                if is_error {
                    return Err(convert::turn_error(
                        api_error_status,
                        error_text.as_deref(),
                        window,
                        SystemTime::now(),
                    ));
                }
                return finished
                    .map(|step| Done {
                        response: step.response,
                        calls: step.calls,
                    })
                    .ok_or_else(|| unavailable("the turn ended without a response"));
            }
            BridgeFrame::RateLimit {
                status, resets_at, ..
            } => {
                window = Some(WindowSeen {
                    rejected: status.as_deref() == Some("rejected"),
                    resets_at,
                });
            }
            BridgeFrame::SessionInit { .. } => {}
            BridgeFrame::Rejected { reason, .. } => {
                return Err(unavailable(format!(
                    "the bridge refused the turn: {reason}"
                )));
            }
            BridgeFrame::Fatal { code, message, .. } => {
                return Err(unavailable(format!(
                    "the bridge stopped ({code}): {message}"
                )));
            }
            other @ (BridgeFrame::Hello { .. } | BridgeFrame::Ready { .. } | BridgeFrame::Bye) => {
                return Err(unavailable(format!("unexpected frame {other:?}")));
            }
        }
    }
}

/// An abnormal end is a transport failure for routing; the child's own output goes
/// to the log, not into an error that reaches the user and the model.
fn bridge_error(error: BridgeError) -> ProviderError {
    match error {
        BridgeError::Eof { stderr_tail } => {
            tracing::warn!(stderr_tail = %stderr_tail, "the Claude Agent SDK bridge ended unexpectedly");
            ProviderError::Transport {
                message: "the Claude Agent SDK bridge ended unexpectedly".to_owned(),
            }
        }
        other => unavailable(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn client() -> ClaudeAgentSdkClient {
        ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: "sdk".into(),
                models: vec!["claude-test".into()],
                bundle_dir: "/nix/store/absent-bridge".into(),
                upstream_addr: "127.0.0.1:9".parse().unwrap(),
                upstream_ca: "/ca.pem".into(),
            },
            None,
        )
    }

    fn request(purpose: &str, user: serde_json::Value) -> ChatRequest {
        serde_json::from_value(json!({
            "model": "claude-test",
            "max_tokens": 1024,
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": "Instructions."}]},
                {"role": "user", "content": user}
            ],
            "observation": {"run_id": "run-unit", "purpose": purpose}
        }))
        .unwrap()
    }

    async fn refusal(request: ChatRequest) -> String {
        client()
            .send(&ProviderAuth::new(""), &request)
            .await
            .unwrap_err()
            .to_string()
    }

    #[tokio::test]
    async fn only_a_runs_own_inference_is_served_and_the_rest_are_refused_by_name() {
        let text = json!([{"type": "text", "text": "hi"}]);
        for purpose in ["compaction", "title", "routing", "escalation_review", "btw"] {
            let error = refusal(request(purpose, text.clone())).await;
            assert!(
                error.contains("a run's own inference only"),
                "{purpose}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn an_image_the_user_attached_is_a_visible_refusal_before_anything_starts() {
        let image = json!([{"type": "image", "media_type": "image/png", "data": "AA"}]);
        let error = refusal(request("agent", image)).await;
        assert!(error.contains("text only"), "{error}");
        assert_eq!(hub::live_sessions(), 0);
    }
}
