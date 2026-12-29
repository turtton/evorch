//! Every effective catalog that carries `ask_user`, read from real requests: each role as a
//! conversation root and as a delegated child, and the Orchestrator as a lane root. Each is
//! compared with what the build before the typed refs sent (`predecessor-ask-user-catalogs.json`):
//! the same names in the same order; only `ask_user` changed, plus the page size that
//! `lane_questions` states.
use super::*;
use providers::ToolSpec;
use providers::provider::claude_agent_sdk::effective_catalog_digest;
use std::collections::BTreeMap;

/// More replies than the runs below can ask for: a child may be nudged before it ends, and
/// the parent is woken by each child's completion.
const REPLIES: usize = 400;

async fn effective_catalogs() -> BTreeMap<String, Vec<ToolSpec>> {
    let h = harness_with_wire(
        Wire::ChatCompletions,
        std::iter::repeat_with(|| text_response("ok"))
            .take(REPLIES)
            .collect(),
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let mut current = settings(&h);
    let route = current.routing.routes["worker"].clone();
    for role in Role::ALL {
        current
            .routing
            .routes
            .entry(role.config_key().into())
            .or_insert_with(|| route.clone());
    }
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("ask-user-catalogs.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let recorder = Arc::new(wait_schema::PredecessorCatalog {
        record_only: true,
        ..Default::default()
    });
    let (runtime, _model, _receiver) = process_with_catalog(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        Some(recorder.clone()),
    );
    let chat = |lane_scope| RunConfig {
        interactive: true,
        keep_alive: true,
        lane_scope,
        ..Default::default()
    };
    let recorded = |run: RunId| {
        recorder
            .recorded
            .lock()
            .unwrap()
            .get(&run.to_string())
            .cloned()
            .expect("the run sent a request")
    };
    let mut catalogs = BTreeMap::new();
    let roots = Role::ALL
        .into_iter()
        .map(|role| {
            (
                role,
                None,
                format!("{}/conversation_root", role.config_key()),
            )
        })
        .chain([(
            Role::Orchestrator,
            Some(event_bus::LaneScope::Lane),
            "orchestrator/lane_root".to_owned(),
        )]);
    for (index, (role, lane_scope, key)) in roots.enumerate() {
        let mut events = runtime.event_bus().subscribe();
        let run = runtime
            .delegate_chat(
                &format!("ask-user-catalog-{index}"),
                role,
                "Task".into(),
                chat(lane_scope),
            )
            .unwrap();
        through_phase(&mut events, run, AgentRunPhase::Waiting).await;
        catalogs.insert(key, recorded(run));
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
    }
    let mut events = runtime.event_bus().subscribe();
    let parent = runtime
        .delegate_chat(
            "ask-user-catalog-parent",
            Role::Orchestrator,
            "Parent".into(),
            chat(None),
        )
        .unwrap();
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    // An Orchestrator is never a delegated child.
    for role in Role::ALL
        .into_iter()
        .filter(|role| *role != Role::Orchestrator)
    {
        let child = runtime
            .delegate_background_as_child(parent, role, "Child task", RunConfig::default())
            .unwrap();
        runtime.wait(child).await.unwrap();
        catalogs.insert(format!("{}/child", role.config_key()), recorded(child));
    }
    runtime.cancel(parent).unwrap();
    runtime.wait(parent).await.unwrap();
    catalogs.retain(|_, tools| tools.iter().any(|tool| tool.name == "ask_user"));
    catalogs
}

#[tokio::test]
async fn every_ask_user_catalog_differs_only_in_ask_user() {
    let recorded: Value =
        serde_json::from_str(include_str!("predecessor-ask-user-catalogs.json")).unwrap();
    let recorded = recorded["catalogs"].as_object().unwrap();
    let catalogs = effective_catalogs().await;
    assert_eq!(
        catalogs.keys().collect::<Vec<_>>(),
        recorded.keys().collect::<Vec<_>>()
    );
    let successor = super::nullable_oracle::expected(ask_user_refs::fixture::successor_unmarked());
    for (key, tools) in &catalogs {
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(json!(names), recorded[key]["tools"], "{key}");
        let asked: Vec<&ToolSpec> = tools.iter().filter(|t| t.name == "ask_user").collect();
        assert_eq!(asked, [&successor], "{key}");
        let old_digest = recorded[key]["digest"].as_str().unwrap();
        let new_digest = effective_catalog_digest(tools);
        println!("{key}: {old_digest} -> {new_digest}");
        assert_ne!(new_digest, old_digest, "{key}");
        // The question page grew since that build, so `lane_questions` now states its new size.
        let mut before_page = tools.clone();
        for tool in before_page
            .iter_mut()
            .filter(|t| t.name == "lane_questions")
        {
            let old = tool
                .description
                .replacen("20 entries/24 KiB", "20 entries/16 KiB", 1);
            assert_ne!(old, tool.description, "{key}");
            tool.description = old;
        }
        assert_eq!(
            effective_catalog_digest(&ask_user_refs::old_tools(&before_page)),
            old_digest,
            "{key}: nothing else differs"
        );
    }
}
