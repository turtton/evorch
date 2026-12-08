//! How the harness reaches a backend: one call at a time, through the product client, with what
//! the call did measured and the host-side signals of that run collected. The same driver serves
//! the rehearsal against the offline stand-in and the measurement itself; only the client's
//! destination differs, and that is not a setting of the harness.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;

use crate::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient,
    ProviderError, Role, StreamEvent, ToolSpec,
    provider::claude_agent_sdk::{
        LaunchFailureNote, LocalProblem, RunEnd, SdkSettings, SdkSignal, SdkSignalEvent,
        local_preflight, release_runs_confirmed, subscribe_signals, take_launch_failure,
        unconfirmed_children,
    },
};

use super::fixture::MAX_OUTPUT_TOKENS;

/// What a finished call hands back.
#[derive(Debug, Clone)]
pub struct Done {
    /// The text of the answer (judged, never stored).
    pub text: String,
    pub message: Message,
    /// The host's own usage of the call: total input (summed once) and cache read.
    pub host_total_input: u64,
    pub host_cache_read: u64,
    pub host_output: u64,
    /// The provider reported the usage at all (a missing one is 0 in the fields above).
    pub host_usage_reported: bool,
    /// The call asks for a tool.
    pub asks_for_tool: bool,
}

/// One call and everything observed of it.
pub struct CallOutput {
    pub result: Result<Done, ProviderError>,
    /// The signals of the call's run that arrived while it ran, in order.
    pub signals: Vec<SdkSignal>,
    /// A signal was lost: the receiver fell behind.
    pub signals_lost: bool,
    /// Monotonic time from the start of the call to the first non-empty text delta.
    pub first_delta: Option<Duration>,
    pub total: Duration,
    /// When the call began and ended on the monotonic clock, to tell calls that ran together
    /// from calls that only both finished.
    pub began: Instant,
    pub ended: Instant,
    /// The call was cut by the agreed end of the measurement.
    pub cut: bool,
    /// What the launch of the call's session noted when it failed, if it did: the kind of the
    /// failure and whether a process of it ever existed.
    pub launch_failure: Option<LaunchFailureNote>,
}

#[async_trait]
pub trait Driver: Send + Sync {
    /// The request of the run `run_id` for the conversation so far: the product's instructions,
    /// ordered catalog and generation settings, and the run it belongs to.
    fn request(&self, run_id: &str, conversation: &[Message]) -> ChatRequest;

    /// Whether this backend reports the signals of the SDK (the native client does not).
    fn reports_signals(&self) -> bool;

    /// Checks this backend's host side with nothing sent: the word of what is missing, if
    /// anything is. Nothing is reserved before it passes.
    async fn preflight(&self) -> Result<(), &'static str> {
        Ok(())
    }

    /// The planned model.
    fn model(&self) -> &str;

    /// Sends `request` once. Never again: a failure is returned as it is.
    async fn send(&self, request: &ChatRequest) -> CallOutput;

    /// Ends the sessions of `runs`, waits, and returns the runs whose processes were not
    /// confirmed gone (none: all confirmed). A confirmation is the retirement's own outcome per
    /// run, not an empty session table. A backend without sessions has nothing to end.
    async fn release(&self, _runs: &[String]) -> Vec<String> {
        Vec::new()
    }
}

/// The instructions, catalog and generation settings of every request of a measurement.
#[derive(Clone)]
pub struct RequestShape {
    pub model: String,
    pub system: String,
    pub tools: Vec<ToolSpec>,
    pub reasoning_effort: String,
}

/// A driver over a product client.
pub struct ClientDriver<C> {
    client: C,
    auth: ProviderAuth,
    shape: RequestShape,
    signals: bool,
    /// The settings whose host side [`Driver::preflight`] checks (the SDK client's own).
    local_check: Option<SdkSettings>,
}

impl<C: ProviderClient> ClientDriver<C> {
    pub const fn new(client: C, auth: ProviderAuth, shape: RequestShape, signals: bool) -> Self {
        Self {
            client,
            auth,
            shape,
            signals,
            local_check: None,
        }
    }

    /// Makes [`Driver::preflight`] check the host side of a launch with `settings`.
    #[must_use]
    pub fn with_local_check(mut self, settings: SdkSettings) -> Self {
        self.local_check = Some(settings);
        self
    }
}

fn text_of(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[async_trait]
impl<C: ProviderClient> Driver for ClientDriver<C> {
    fn request(&self, run_id: &str, conversation: &[Message]) -> ChatRequest {
        let mut messages = vec![Message {
            role: Role::System,
            content: vec![ContentBlock::Text {
                text: self.shape.system.clone(),
            }],
        }];
        messages.extend_from_slice(conversation);
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: self.shape.model.clone(),
            messages,
            tools: self.shape.tools.clone(),
            temperature: None,
            max_tokens: Some(MAX_OUTPUT_TOKENS),
            reasoning_effort: Some(self.shape.reasoning_effort.clone()),
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: Some(ObservationContext {
                run_id: run_id.to_owned(),
                ..Default::default()
            }),
        }
    }

    fn reports_signals(&self) -> bool {
        self.signals
    }

    async fn preflight(&self) -> Result<(), &'static str> {
        match &self.local_check {
            Some(settings) => local_preflight(settings).await.map_err(LocalProblem::word),
            None => Ok(()),
        }
    }

    fn model(&self) -> &str {
        &self.shape.model
    }

    async fn release(&self, runs: &[String]) -> Vec<String> {
        if !self.signals {
            return Vec::new();
        }
        let ends = release_runs_confirmed(runs).await;
        // Confirmed is a retirement observed gone, or a launch that spawned nothing. A run with
        // neither (no session, no result) is not confirmed: an empty table proves nothing.
        let mut unconfirmed: Vec<String> = ends
            .into_iter()
            .filter(|(_, end)| !RunEnd::is_confirmed(end))
            .map(|(run, _)| run)
            .collect();
        // A child the ledger let go of without a confirmed reap is not confirmed gone either.
        if unconfirmed.is_empty() && unconfirmed_children() > 0 {
            unconfirmed.extend(runs.iter().cloned());
        }
        unconfirmed
    }

    async fn send(&self, request: &ChatRequest) -> CallOutput {
        let run_id = request
            .observation
            .as_ref()
            .map(|o| o.run_id.clone())
            .unwrap_or_default();
        let mut receiver = subscribe_signals();
        let started = Instant::now();
        let mut first_delta = None;
        let result = match self.client.stream(&self.auth, request).await {
            Err(error) => Err(error),
            Ok(mut stream) => {
                let mut outcome = Err(ProviderError::Timeout);
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(StreamEvent::TextDelta { text }) => {
                            if first_delta.is_none() && !text.is_empty() {
                                first_delta = Some(started.elapsed());
                            }
                        }
                        Ok(StreamEvent::Completed { response }) => {
                            let message = response.message;
                            outcome = Ok(Done {
                                text: text_of(&message),
                                asks_for_tool: message
                                    .content
                                    .iter()
                                    .any(|block| matches!(block, ContentBlock::ToolUse { .. })),
                                message,
                                host_total_input: response.usage.input_tokens,
                                host_cache_read: response.usage.cache_read_tokens,
                                host_output: response.usage.output_tokens,
                                host_usage_reported: response.usage_reported,
                            });
                            break;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            outcome = Err(error);
                            break;
                        }
                    }
                }
                outcome
            }
        };
        let total = started.elapsed();
        let launch_failure = if result.is_err() {
            take_launch_failure(&run_id)
        } else {
            None
        };
        let mut signals = Vec::new();
        let mut lost = false;
        loop {
            match receiver.try_recv() {
                Ok(SdkSignalEvent { run_id: id, signal }) => {
                    if id == run_id {
                        signals.push(signal);
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => lost = true,
                Err(_) => break,
            }
        }
        CallOutput {
            result,
            signals,
            signals_lost: lost,
            first_delta,
            total,
            began: started,
            ended: started + total,
            cut: false,
            launch_failure,
        }
    }
}
