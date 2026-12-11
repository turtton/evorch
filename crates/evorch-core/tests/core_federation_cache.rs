//! A notice from a cluster core, delivered to a lead's running conversation through the
//! production core, never rewrites what the conversation already sent to the provider
//! (ADR 0050, cache gate K-1; the resident Claude Agent SDK path is a separate gate).
//!
//! One lead conversation runs on the production wire (routing, HTTP) with the shared
//! input-derived cache fixture. A lane of the lead runs on a scripted cluster, behind the same
//! `ClusterLink` the relay-backed link implements, and the production link (`Bridge`) reads its
//! journal. Between the lead's turns:
//!   (a) a notice arrives and is accepted, and it reaches the conversation once, appended after
//!       the previous answer;
//!   (b) a second notice's page is read but the link drops before it is committed: nothing is
//!       sent, and when it is read again it reaches the conversation once.
//! Every request must extend the one before it with the same tools, model and affinity key, each
//! notice must appear once, and the provider's cache must be reused. The ledger is independent of
//! the journal: the expected notice ids come from the script, and what the conversation received
//! is counted from its own delivery receipts.
//!
//! Nothing waits for time: each step is a round of the link driven to its end, or an event the
//! runtime emits.
use std::collections::BTreeMap;
use std::sync::Arc;

use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, ProviderEvent};
use evorch_core::federation::bridge::{Bridge, LinkState};
use storage::federation_link::NewFedLane;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_host::provenance::local_desktop;
use workbench_protocol::commands::{Command, ComposerRole, SendChat};
use workbench_protocol::ids::{ProjectId, SubmissionId, ThreadId};
use workspace_state::{
    ProjectId as StateProject, SidebarDocument, SidebarStore, ThreadId as StateThread, ThreadRecord,
};

#[allow(dead_code)]
#[path = "../../runtime/tests/mcp_cache_support/mod.rs"]
mod cache;
#[path = "support/federation_fake.rs"]
mod fake;

const THREAD: &str = "t1";
const FIRST: &str = "FEDNOTICE-ONE";
const SECOND: &str = "FEDNOTICE-TWO";

struct Unisolated;
impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

fn count(request: &serde_json::Value, needle: &str) -> usize {
    request["messages"].to_string().matches(needle).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn cluster_notices_keep_the_sent_prefix_on_the_production_wire() {
    let project = cache::Project::new();
    let provider = cache::Provider::new(false).await;
    let config = cache::configuration(&provider);
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!("version = {}\n", config::CURRENT_VERSION),
    )
    .unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
    document.sidebar.threads.push(ThreadRecord::new(
        StateThread::new(THREAD),
        StateProject::new("p"),
        "first",
    ));
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let provider_bus = Arc::new(event_bus::EventBus::new(4096));
    let mut provider_events = provider_bus.subscribe();
    let model = workbench_host::bootstrap::models::compose_production_model(
        &config,
        &workbench_host::bootstrap::models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(user.clone()),
                ..Default::default()
            },
            credential_store: project.secrets.clone(),
            bus: provider_bus.clone(),
            env: Arc::new(routing::MapEnv::from_iter([(
                "MCP_CACHE_KEY",
                "fixture-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
        },
    )
    .unwrap();
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model,
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut h = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };
    let mut seen_events: Vec<event_bus::Event> = Vec::new();

    // Turn one.
    provider.enqueue(vec![cache::answer()]);
    let run: runtime::RunId = {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new(THREAD).unwrap(),
            submission_id: SubmissionId::new("00000000-0000-4000-8000-000000000009").unwrap(),
            composer_role: ComposerRole::Worker,
            text: cache::GOAL.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
        host.reserve_new_chat_thread(&send).unwrap();
        host.handle_command(
            Command::Conversation(
                workbench_protocol::namespaces::ConversationCommand::SendChat(send),
            ),
            local_desktop(),
        )
        .unwrap()
        .run_id
        .unwrap()
        .as_str()
        .parse()
        .unwrap()
    };
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    assert_eq!(provider.requests().len(), 1);

    // The lead has a lane on the scripted cluster, and the production link serves it.
    let storage = core.storage_writer().clone();
    let binding = storage
        .federation_ensure_binding("homelab".into(), "ctx".into(), "evorch".into())
        .unwrap();
    let lane = "fed-lane-cache".to_owned();
    storage
        .federation_open_intent(NewFedLane {
            lane_id: lane.clone(),
            lead_thread_id: THREAD.into(),
            creation_key: "cache".into(),
            request_hash: "hash".into(),
            binding_id: binding.clone(),
            remote_project_id: "project".into(),
            policy: "attached".into(),
            objective_preview: "work".into(),
            open_payload_json:
                serde_json::json!({"remote_project_id": "project", "brief_json": "{}"}).to_string(),
            at_ns: 5,
        })
        .unwrap();
    let connector = Arc::new(fake::Connector::default());
    let cluster = connector.add("homelab", "instance-1");
    let runtime = core.runtime.clone();
    let bridge = Bridge::new(
        storage.clone(),
        vec![fake::kubectl("homelab", "ctx", "statefulset/core")],
        connector,
        runtime.federation_wake_handle(),
        Arc::new(|| {}),
    );
    let mut link = LinkState::default();
    bridge.round(&binding, &mut link).await;
    let remote = format!("remote-{lane}");
    assert_eq!(
        provider.requests().len(),
        1,
        "opening the lane sends nothing to the model"
    );

    // (a) A notice arrives: one more request, appended after the previous answer.
    cluster.lock().unwrap().append_with(
        "notice-ready",
        &remote,
        &lane,
        "ready",
        false,
        serde_json::json!({"summary": FIRST}),
    );
    provider.enqueue(vec![cache::answer()]);
    bridge.round(&binding, &mut link).await;
    runtime.federation_present().await;
    seen_events.extend(cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await);
    assert_eq!(provider.requests().len(), 2, "one notice, one request");

    // (b) The link drops after a page is read and before it is committed: the page counts for
    // nothing, and read again it reaches the conversation once.
    {
        let mut c = cluster.lock().unwrap();
        c.append_with(
            "notice-failed",
            &remote,
            &lane,
            "failed",
            false,
            serde_json::json!({"summary": SECOND}),
        );
        c.drop_after_next_fetch = true;
    }
    bridge.round(&binding, &mut link).await;
    runtime.federation_present().await;
    assert_eq!(
        provider.requests().len(),
        2,
        "a page that was not committed sends nothing"
    );
    provider.enqueue(vec![cache::answer()]);
    bridge.round(&binding, &mut link).await;
    bridge.round(&binding, &mut link).await;
    runtime.federation_present().await;
    seen_events.extend(cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await);
    assert_eq!(
        cluster.lock().unwrap().fetches,
        [0, 1, 1],
        "the dropped page was read again from the same cursor"
    );

    // Turn four is an ordinary one.
    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue after the cluster notices".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    let seen: Vec<(usize, usize)> = requests
        .iter()
        .map(|r| (count(r, FIRST), count(r, SECOND)))
        .collect();
    assert_eq!(
        seen,
        [(0, 0), (1, 0), (1, 1), (1, 1)],
        "each notice is in the conversation once, from the request that carries it on"
    );
    cache::assert_frozen(&provider, &requests);
    for pair in requests.windows(2) {
        for field in ["model", "prompt_cache_key"] {
            assert_eq!(pair[0][field], pair[1][field], "{field}");
        }
    }

    // The ledger: the ids the script journaled, the notices this core accepted, and the
    // receipts the conversation holds are the same, once each.
    let expected: BTreeMap<String, usize> = [("notice-ready", 1), ("notice-failed", 1)]
        .into_iter()
        .map(|(id, n)| (id.to_owned(), n))
        .collect();
    let accepted: BTreeMap<String, usize> = storage
        .federation_notices(binding.clone())
        .unwrap()
        .into_iter()
        .filter(|n| n.state == "accepted")
        .fold(BTreeMap::new(), |mut map, n| {
            *map.entry(n.notice_id).or_default() += 1;
            map
        });
    assert_eq!(accepted, expected, "accepted notices");
    let mut received: BTreeMap<String, usize> = BTreeMap::new();
    for event in seen_events {
        if let EventKind::Lifecycle(LifecycleEvent::HarnessNoticeDelivered {
            notification_id, ..
        }) = event.kind
            && let Some(notice) = storage.federation_notice(notification_id).unwrap()
        {
            *received.entry(notice.notice_id).or_default() += 1;
        }
    }
    assert_eq!(received, expected, "receipts of the conversation");

    let mut completions = Vec::new();
    while completions.len() < 4 {
        let event = provider_events.recv().await.unwrap();
        if matches!(
            event.kind,
            EventKind::Provider(ProviderEvent::RequestCompleted { .. })
        ) {
            completions.push(event);
        }
    }
    cache::assert_usage_reuse(&completions, 4);
    provider.assert_drained();
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.shutdown().await.unwrap();
}
