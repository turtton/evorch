//! A run whose role chain keeps switching members without ever getting a response ends with a
//! reason that names the switch limit and the last provider failure, not internal wording.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent};
use providers::{ChatResponse, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RuntimeError};
use tools::ToolExecutor;

/// Every request fails on one member and the router moves the pin to the next.
#[derive(Default)]
struct AlwaysSwitching {
    requests: AtomicU32,
}

#[async_trait]
impl AgentModel for AlwaysSwitching {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let n = self.requests.fetch_add(1, Ordering::SeqCst);
        Err(RuntimeError::ModelSwitch {
            member: None,
            selected: format!("profile-{}/model", n + 1),
            resummarize: false,
            last_failure: Some(format!(
                "profile=profile-{n} model=model: HTTP 400 request {n}"
            )),
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "profile-0/model".into()
    }
}

// Given: a model that answers every request with a member switch after a provider failure
// When: the run is started and the switch limit is reached
// Then: the run ends in Error; its reason states the switch count and the last failure, and
// carries none of the internal "preparing the history" wording
#[tokio::test]
async fn reaching_the_switch_limit_reports_the_switches_and_the_last_provider_failure() {
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let model = Arc::new(AlwaysSwitching::default());
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone());
    let run = runtime.delegate_background(Role::Worker, "hello".into(), RunConfig::default());
    let reason = loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Error,
            reason,
            ..
        }) = events.recv().await.unwrap().kind
            && run_id == run.to_string()
        {
            break reason.unwrap();
        }
    };
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Error);

    let requests = model.requests.load(Ordering::SeqCst);
    assert_eq!(requests, 17, "16 switches are prepared, the 17th stops");
    assert!(reason.contains("16 回"), "{reason}");
    assert!(
        reason.contains(&format!(
            "profile=profile-{} model=model: HTTP 400",
            requests - 1
        )),
        "{reason}"
    );
    for internal in ["履歴を整え", "切り替える前に"] {
        assert!(!reason.contains(internal), "{reason}");
    }
}
