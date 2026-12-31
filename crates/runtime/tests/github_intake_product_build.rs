//! A product build accepts no GitHub intake: the purpose is refused before anything is
//! written, even with a declared, current authority. Only a build without
//! `runtime/test-support` shows that; CI's test groups turn the feature on, so ci.yml runs
//! this target in a step of its own.
#![cfg(not(feature = "test-support"))]

use std::sync::Arc;

use config::{GithubGeneration, agent_categories::CategoryId};
use event_bus::EventBus;
use runtime::github_intake::{GithubClaim, GithubIntakeAuthority};
use runtime::{AgentRuntime, Role, RunConfig, RunPurpose, RunStore};

const THREAD: &str = "thread-github";
const PROMPT: &str = "prompt-github";

struct Current;

impl GithubIntakeAuthority for Current {
    fn is_current(&self, _: GithubClaim<'_>) -> bool {
        true
    }
}

struct NoModel;

#[async_trait::async_trait]
impl runtime::AgentModel for NoModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        unreachable!("a refused intake sends nothing")
    }
}

#[tokio::test]
async fn normal_build_refuses_github_purpose_before_any_write() {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("product.sqlite3"),
        ..storage::StorageConfig::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(16));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(NoModel),
    )
    .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    runtime.declare_github_intake(Arc::new(Current));

    let error = runtime
        .delegate_chat_seeded(
            THREAD,
            Role::Orchestrator,
            "hi".into(),
            RunConfig {
                project_root: Some(dir.path().to_path_buf()),
                purpose: RunPurpose::GithubIntake {
                    generation: GithubGeneration::from_u64(3),
                },
                category: Some(CategoryId::Intake.as_str().into()),
                conversation: true,
                interactive: true,
                keep_alive: true,
                initial_prompt_id: Some(PROMPT.into()),
                ..RunConfig::default()
            },
            None,
        )
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("A GitHub intake conversation cannot be started"),
        "{error}"
    );
    assert_eq!(runtime.latest_chat_run(THREAD).unwrap(), None);
    assert!(
        runtime
            .host_input_receipts(&[PROMPT.to_string()])
            .unwrap()
            .is_empty()
    );
    let database = rusqlite::Connection::open(&config.db_path).unwrap();
    for table in [
        "thread_root_starts",
        "host_input_receipts",
        "review_evidence",
    ] {
        let rows: i64 = database
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
}
