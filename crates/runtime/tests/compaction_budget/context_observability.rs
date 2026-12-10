use crate::support;
use config::CompactionConfig;
use event_bus::{EventBus, EventKind, LifecycleEvent, RunActivity};
use providers::{FinishReason, Usage};
use runtime::{AgentRuntime, Role, RunConfig, RunContextUsage};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use support::{ScriptedModel, text_response, tool_response};
use tokio::sync::Notify;
use tools::ToolExecutor;
#[tokio::test]
async fn latest_context_breakdown_separates_schema_history_and_tool_payload() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("large.txt");
    std::fs::write(&file, "tool output line\n".repeat(150)).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let executor = ToolExecutor::with_standard_tools(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    );
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "read",
            "read",
            serde_json::json!({"path":file}),
        )),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let runtime = AgentRuntime::new(bus, Arc::new(executor), model);
    let run = runtime.delegate_background(
        Role::Worker,
        "Inspect the file".into(),
        RunConfig::default(),
    );
    runtime.wait(run).await.unwrap();
    let mut estimates = vec![];
    let mut activities = vec![];
    for event in support::drain_events(&mut events).await {
        if let EventKind::Lifecycle(LifecycleEvent::RunProgress {
            activity, context, ..
        }) = event.kind
        {
            activities.push(activity);
            if let Some(c) = context {
                estimates.push(c);
            }
        }
    }
    assert_eq!(estimates.len(), 2);
    assert!(estimates[0].tool_definitions > 0);
    assert_eq!(estimates[0].tool_outputs, 0);
    assert!(estimates[1].tool_outputs > 100);
    assert!(estimates[1].projected_tokens > estimates[0].projected_tokens);
    assert!(estimates[1].projected_tokens >= estimates[1].tool_definitions);
    assert!(activities.contains(&RunActivity::Tools));
    assert_eq!(activities.last(), Some(&RunActivity::Idle));
}

#[tokio::test]
async fn latest_request_occupancy_starts_with_an_estimate_and_uses_only_reported_usage() {
    for (reported, dedicated, expected) in [
        (true, Some(3_000), Some(3_000)),
        (true, None, Some(13_100)),
        (false, Some(3_000), None),
    ] {
        let window = 12_000;
        let gate = Arc::new(Notify::new());
        let mut response = text_response("done", FinishReason::Stop);
        response.usage = Usage {
            input_tokens: 13_000,
            output_tokens: 100,
            context_tokens: dedicated,
            ..Usage::default()
        };
        response.usage_reported = reported;
        let bus = Arc::new(EventBus::new(128));
        let mut events = bus.subscribe();
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            Arc::new(ScriptedModel::gated([Ok(response)], gate.clone())),
        )
        .with_compaction(CompactionConfig {
            context_window_tokens: window,
            ..Default::default()
        });
        let run = runtime.delegate_background(Role::Worker, "hello".into(), RunConfig::default());
        let estimated = loop {
            if let EventKind::Lifecycle(LifecycleEvent::RunProgress {
                context: Some(context),
                ..
            }) = events.recv().await.unwrap().kind
            {
                assert_eq!(context.window_tokens, window);
                assert!((1..window).contains(&context.projected_tokens));
                break context.projected_tokens;
            }
        };
        assert_eq!(
            runtime.run_context_usage(run),
            Some(RunContextUsage {
                used_tokens: estimated,
                window_tokens: window,
            })
        );
        gate.notify_one();
        loop {
            if let EventKind::Lifecycle(LifecycleEvent::RunProgress {
                activity: RunActivity::Idle,
                ..
            }) = events.recv().await.unwrap().kind
            {
                break;
            }
        }
        let occupancy = Some(RunContextUsage {
            used_tokens: expected.unwrap_or(estimated),
            window_tokens: window,
        });
        assert_eq!(runtime.run_context_usage(run), occupancy);
        runtime.wait(run).await.unwrap();
        assert_eq!(runtime.run_context_usage(run), occupancy);
    }
}

#[tokio::test]
async fn goal_budget_rejection_keeps_the_last_sent_requests_context() {
    use event_bus::AgentRunPhase;
    use runtime::budget_tracker::ResourceLimit;

    const WINDOW: u64 = 12_000;
    const CONTEXT: u64 = 3_000;
    const INPUT: u64 = 300;
    const OUTPUT: u64 = 100;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("fixture.txt");
    std::fs::write(&file, "fixture").unwrap();
    for (limit, requests, expected_context) in [
        (0, 0, None),
        (
            INPUT + OUTPUT,
            1,
            Some(RunContextUsage {
                used_tokens: CONTEXT,
                window_tokens: WINDOW,
            }),
        ),
    ] {
        let mut response = tool_response("read-fixture", "read", serde_json::json!({"path": file}));
        response.usage = Usage {
            input_tokens: INPUT,
            output_tokens: OUTPUT,
            context_tokens: Some(CONTEXT),
            ..Usage::default()
        };
        let model = Arc::new(ScriptedModel::new([Ok(response)]));
        let bus = Arc::new(EventBus::new(128));
        let mut events = bus.subscribe();
        let executor = ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        );
        let runtime = AgentRuntime::new(bus, Arc::new(executor), model.clone()).with_compaction(
            CompactionConfig {
                context_window_tokens: WINDOW,
                ..Default::default()
            },
        );
        let run = runtime.reserve_run_id();
        let thread = "context-budget";
        runtime.bind_thread_root(thread, run).unwrap();
        let goal = runtime
            .create_thread_goal(
                thread,
                run,
                "Read the fixture".into(),
                vec!["Confirm the fixture contents".into()],
            )
            .unwrap();
        runtime
            .set_goal_checks_paused(thread, &goal.goal_id, true)
            .unwrap();
        let mut config = RunConfig::default();
        // Exactly the limit is legal for the completed response but disallows
        // starting the next request, even before that request incurs any usage.
        config.budget.max_tokens = ResourceLimit::Bounded(limit);
        runtime
            .spawn_reserved(run, None, Role::Worker, "Read the fixture", config)
            .unwrap();
        assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
        let events = events.drain_pending_snapshot();
        assert!(events.iter().any(|event| matches!(&event.kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error, reason: Some(reason), ..
            }) if reason == "Goal cumulative budget exhausted"
        )));
        assert_eq!(model.observed().await.len(), requests);
        assert_eq!(runtime.run_context_usage(run), expected_context);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event.kind,
                    EventKind::Lifecycle(LifecycleEvent::RunProgress {
                        context: Some(_),
                        ..
                    })
                ))
                .count(),
            requests,
        );
    }
}

#[tokio::test]
async fn context_observation_uses_the_new_models_window_on_the_retried_request() {
    #[derive(Default)]
    struct Switch {
        switched: AtomicBool,
        gate: Notify,
    }

    #[async_trait::async_trait]
    impl runtime::AgentModel for Switch {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            if self.switched.load(Ordering::Acquire) {
                "new"
            } else {
                "old"
            }
            .into()
        }

        fn catalog_context_window(&self, model: &str) -> Option<u64> {
            match model {
                "new" => Some(12_000),
                "old" => Some(24_000),
                _ => None,
            }
        }

        async fn complete(
            &self,
            _: &runtime::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
            self.gate.notified().await;
            if self.switched.swap(true, Ordering::AcqRel) {
                let mut response = text_response("done", FinishReason::Stop);
                response.usage_reported = true;
                response.usage.context_tokens = Some(3_000);
                Ok(response)
            } else {
                Err(runtime::RuntimeError::ModelSwitch {
                    member: None,
                    selected: "new".into(),
                    resummarize: false,
                    last_failure: None,
                })
            }
        }
    }

    let model = Arc::new(Switch::default());
    let bus = Arc::new(EventBus::new(128));
    let mut events = bus.subscribe();
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone());
    let run = runtime.delegate_background(Role::Worker, "hello".into(), RunConfig::default());
    for window in [24_000, 12_000] {
        loop {
            if let EventKind::Lifecycle(LifecycleEvent::RunProgress {
                context: Some(context),
                ..
            }) = events.recv().await.unwrap().kind
            {
                assert_eq!(context.window_tokens, window);
                assert_eq!(
                    runtime.run_context_usage(run),
                    Some(RunContextUsage {
                        used_tokens: context.projected_tokens,
                        window_tokens: window,
                    })
                );
                model.gate.notify_one();
                break;
            }
        }
    }
    assert_eq!(
        runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    assert_eq!(
        runtime.run_context_usage(run),
        Some(RunContextUsage {
            used_tokens: 3_000,
            window_tokens: 12_000
        })
    );
}
