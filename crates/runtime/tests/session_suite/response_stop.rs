//! Stop/Cancel accepted as a provider response becomes ready keeps its terminal meaning.
use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent, MessageEvent};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::{
    AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RuntimeError, StopScope,
};
use std::sync::{Arc, OnceLock, Weak};

#[derive(Clone, Copy)]
enum Interrupt {
    None,
    Stop,
    Cancel,
}

struct Model {
    runtime: OnceLock<Weak<AgentRuntime>>,
    interrupt: Interrupt,
}

#[async_trait::async_trait]
impl AgentModel for Model {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let runtime = self.runtime.get().unwrap().upgrade().unwrap();
        let run = invocation.run_id.parse().unwrap();
        // The select has already polled cancellation as Pending. Accept the
        // interrupt in this same poll, then return Ready: response selection
        // wins, but its subsequent mutation validation must honor the fence.
        match self.interrupt {
            Interrupt::None => {}
            Interrupt::Stop => runtime.stop(run, StopScope::SelfOnly).unwrap(),
            Interrupt::Cancel => runtime.cancel(run).unwrap(),
        }
        Ok(ChatResponse {
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "response".into(),
                }],
            },
            finish_reason: FinishReason::Stop,
            usage: Default::default(),
            usage_reported: true,
        })
    }
}

#[tokio::test]
async fn ready_response_preserves_stop_cancel_and_normal_completion() {
    for (interrupt, expected, reason) in [
        (Interrupt::Stop, AgentRunPhase::Stopped, Some("stopped")),
        (
            Interrupt::Cancel,
            AgentRunPhase::Error,
            Some(event_bus::CANCELLED_REASON),
        ),
        (Interrupt::None, AgentRunPhase::Done, None),
    ] {
        let bus = Arc::new(EventBus::new(128));
        let model = Arc::new(Model {
            runtime: OnceLock::new(),
            interrupt,
        });
        let runtime = Arc::new(AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus.clone())),
            model.clone(),
        ));
        model.runtime.set(Arc::downgrade(&runtime)).unwrap();
        let mut events = bus.subscribe();
        let run = runtime.delegate_background(Role::Worker, "answer".into(), RunConfig::default());
        assert_eq!(runtime.wait(run).await.unwrap(), expected);
        let mut outputs = Vec::new();
        loop {
            match events.recv().await.unwrap().kind {
                EventKind::Message(MessageEvent::MessageCompleted { run_id, text })
                    if run_id == run.to_string() =>
                {
                    outputs.push(text)
                }
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to,
                    reason: actual,
                    ..
                }) if run_id == run.to_string()
                    && matches!(
                        to,
                        AgentRunPhase::Stopped | AgentRunPhase::Error | AgentRunPhase::Done
                    ) =>
                {
                    assert_eq!(to, expected);
                    assert_eq!(actual.as_deref(), reason);
                    break;
                }
                _ => {}
            }
        }
        if matches!(interrupt, Interrupt::None) {
            assert_eq!(outputs, ["response"]);
        } else {
            assert!(
                outputs.is_empty(),
                "a fenced response must not be committed"
            );
        }
    }
}
