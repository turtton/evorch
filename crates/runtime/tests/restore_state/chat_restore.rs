use crate::support;

#[path = "chat_restore/secrets.rs"]
mod secrets;

use event_bus::{AgentRunPhase, EventBus};
use providers::{ContentBlock, FinishReason, Message};
use runtime::{AgentRuntime, Role, RunConfig, RunStore};
use std::sync::Arc;
use storage::{Storage, StorageConfig};
use support::{ScriptedModel, text_response};
use tools::ToolExecutor;

fn runtime(model: Arc<ScriptedModel>, config: &StorageConfig, storage: &Storage) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(128));
    AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_run_store(RunStore::open(config, storage.handle()).unwrap())
}

fn user(text: &str) -> Message {
    Message {
        role: providers::Role::User,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

#[tokio::test]
async fn followup_restores_terminal_orchestrator_chat_record() {
    // Given: a terminal orchestrator chat with persisted context.
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("chat.sqlite3"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let answer = text_response("prior answer", FinishReason::Stop);
    let model = Arc::new(ScriptedModel::new([
        Ok(answer.clone()),
        Ok(text_response("next answer", FinishReason::Stop)),
    ]));
    let runtime = runtime(model.clone(), &config, &storage);
    let prior = runtime.delegate_background(
        Role::Orchestrator,
        "prior request".into(),
        RunConfig {
            name: Some(format!("chat:{}:thread", Role::Orchestrator.name())),
            ..RunConfig::default()
        },
    );
    runtime.wait(prior).await.unwrap();
    // When: the orchestrator chat receives another request.
    let result = runtime.delegate_chat(
        "thread",
        Role::Orchestrator,
        "followup".into(),
        RunConfig::default(),
    );
    // Then: the orchestrator snapshot is accepted and its context reaches the model.
    assert!(result.is_ok(), "orchestrator chat must restore: {result:?}");
    let run = result.unwrap();
    runtime.wait(run).await.unwrap();
    assert_eq!(
        runtime
            .list_agents()
            .iter()
            .find(|agent| agent.run_id == run)
            .unwrap()
            .role_name,
        Role::Orchestrator.name()
    );
    assert_eq!(
        model.observed().await[1],
        vec![user("prior request"), answer.message, user("followup")]
    );
}

#[tokio::test]
async fn chat_restore_rejects_cross_role_record() {
    for (requested, stored) in [
        (Role::Worker, Role::Orchestrator),
        (Role::Orchestrator, Role::Worker),
    ] {
        // Given: a record under the requested chat identity carries the other role.
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("chat.sqlite3"),
            ..StorageConfig::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let model = Arc::new(ScriptedModel::new([Ok(text_response(
            "answer",
            FinishReason::Stop,
        ))]));
        let runtime = runtime(model, &config, &storage);
        let prior = runtime.delegate_background(
            stored,
            "private context".into(),
            RunConfig {
                name: Some(format!("chat:{}:thread", requested.name())),
                ..RunConfig::default()
            },
        );
        runtime.wait(prior).await.unwrap();
        // When: the opposite role requests restoration.
        let result =
            runtime.delegate_chat("thread", requested, "followup".into(), RunConfig::default());
        // Then: no cross-role context is restored.
        assert!(
            matches!(result, Err(runtime::RuntimeError::RunRestoreFailed { .. })),
            "{requested:?} must reject {stored:?} record, got {result:?}"
        );
    }
}

#[tokio::test]
async fn latest_terminal_chat_preserves_checkpoints_and_ignores_other_threads() {
    // Given: two terminal snapshots for one chat plus a newer unrelated chat.
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("chat.sqlite3"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let database = storage::Database::open(&config).unwrap();
    let model = Arc::new(ScriptedModel::new(
        (0..4).map(|_| Ok(text_response("answer", FinishReason::Stop))),
    ));
    let runtime = runtime(model.clone(), &config, &storage);
    let mut selected = None;
    for (index, name) in [
        "chat:Worker:thread",
        "chat:Worker:thread",
        "chat:Worker:other",
    ]
    .into_iter()
    .enumerate()
    {
        let run = runtime.delegate_background(
            Role::Worker,
            format!("turn-{index}"),
            RunConfig {
                name: Some(name.into()),
                ..RunConfig::default()
            },
        );
        runtime.wait(run).await.unwrap();
        if index == 1 {
            selected = Some(run);
        }
    }
    let mut record = database
        .run_context(&selected.unwrap().to_string())
        .unwrap()
        .unwrap();
    let checkpoint = runtime::CompactionCheckpoint {
        id: "checkpoint-1".into(),
        summary: user("summary"),
        range: (0, 2),
        protects_history: false,
        sdk_projection: None,
    };
    record.checkpoints_json = serde_json::to_string(&vec![checkpoint.clone()]).unwrap();
    storage.handle().upsert_run_context(&record).unwrap();
    // When: the selected thread receives another message.
    let run = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "followup".into(),
            RunConfig::default(),
        )
        .unwrap();
    runtime.wait(run).await.unwrap();
    // Then: the newest matching snapshot's compacted window and raw checkpoint survive.
    assert_eq!(
        model.observed().await[3],
        vec![user("summary"), user("followup")]
    );
    let saved = database.run_context(&run.to_string()).unwrap().unwrap();
    let checkpoints: Vec<runtime::CompactionCheckpoint> =
        serde_json::from_str(&saved.checkpoints_json).unwrap();
    assert_eq!(checkpoints, vec![checkpoint]);
    let messages: Vec<Message> = serde_json::from_str(&saved.messages_json).unwrap();
    assert_eq!(messages[0], user("turn-1"));
}

#[tokio::test]
async fn followup_restores_signed_anthropic_blocks_in_order_when_original_run_gone() {
    // Given: a terminal chat snapshot, with no original runtime left in memory.
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("chat.sqlite3"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let mut answer = text_response("turn-1-answer", FinishReason::Stop);
    answer.message.content = vec![
        ContentBlock::Anthropic {
            block: serde_json::json!({"type":"thinking","thinking":"verified reasoning","signature":"sk-abcdefghijklmnopqrstuvwxyz0123456789"}),
            prefix_hash: Some("original-prefix-fingerprint".into()),
        },
        ContentBlock::Anthropic {
            block: serde_json::json!({"type":"redacted_thinking","data":"sk-abcdefghijklmnopqrstuvwxyz0123456789"}),
            prefix_hash: Some("original-prefix-fingerprint".into()),
        },
        ContentBlock::Anthropic {
            block: serde_json::json!({"type":"server_tool_use","id":"server-1","name":"web_search","input":{"query":"safe query"}}),
            prefix_hash: None,
        },
        ContentBlock::Anthropic {
            block: serde_json::json!({"type":"text","text":"turn-1-answer","citations":[{"type":"web_search_result_location","url":"https://example.com","title":"source","cited_text":"evidence"}]}),
            prefix_hash: None,
        },
        ContentBlock::Text {
            text: "turn-1-answer".into(),
        },
    ];
    let model = Arc::new(ScriptedModel::new([
        Ok(answer.clone()),
        Ok(text_response("turn-2-answer", FinishReason::Stop)),
    ]));
    let first = runtime(model.clone(), &config, &storage);
    let run = first.delegate_background(
        Role::Worker,
        "turn-1".into(),
        RunConfig {
            name: Some("chat:Worker:thread".into()),
            ..RunConfig::default()
        },
    );
    assert_eq!(first.wait(run).await.unwrap(), AgentRunPhase::Done);
    let database = storage::Database::open(&config).unwrap();
    let record = database.run_context(&run.to_string()).unwrap().unwrap();
    let saved: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    assert_eq!(saved[1], answer.message);
    drop(first);
    let next = runtime(model.clone(), &config, &storage);
    // When: a follow-up is submitted through the chat continuation entry point.
    let run = next
        .delegate_chat(
            "thread",
            Role::Worker,
            "turn-2".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(next.wait(run).await.unwrap(), AgentRunPhase::Done);
    // Then: the provider sees both prior turns before the new user message.
    let observed = model.observed().await;
    assert_eq!(
        observed[1],
        vec![user("turn-1"), answer.message, user("turn-2")]
    );
}

#[tokio::test]
async fn followup_without_prior_terminal_snapshot_behaves_as_new_run() {
    // Given: an empty run store.
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("chat.sqlite3"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let model = Arc::new(ScriptedModel::new([Ok(text_response(
        "answer",
        FinishReason::Stop,
    ))]));
    let runtime = runtime(model.clone(), &config, &storage);
    // When: the first chat is submitted.
    let run = runtime
        .delegate_chat("thread", Role::Worker, "first".into(), RunConfig::default())
        .unwrap();
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
    // Then: only the current user message reaches the provider.
    assert_eq!(model.observed().await, vec![vec![user("first")]]);
}

#[tokio::test]
async fn restored_chat_continues_in_the_project_it_was_started_in() {
    // Given: a terminal chat that worked in `started`, with project-scoped rules.
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let other = dir.path().join("other");
    let config = StorageConfig {
        db_path: dir.path().join("chat.sqlite3"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response("prior answer", FinishReason::Stop)),
        Ok(text_response("next answer", FinishReason::Stop)),
    ]));
    let runtime =
        runtime(model, &config, &storage).with_project_rules(Arc::new(runtime::RulesSource::new(
            runtime::ProjectTrust::Unapproved,
            runtime::RulesSettings::from(&config::RulesConfig::default()),
            None,
            None,
            None,
        )));
    let chat = || RunConfig {
        name: Some(format!("chat:{}:thread", Role::Worker.name())),
        ..RunConfig::default()
    };
    let prior = runtime.delegate_background(
        Role::Worker,
        "prior request".into(),
        RunConfig {
            project_root: Some(started.clone()),
            ..chat()
        },
    );
    runtime.wait(prior).await.unwrap();
    // When: the conversation continues while the host names another project.
    let run = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "followup".into(),
            RunConfig {
                project_root: Some(other),
                ..RunConfig::default()
            },
        )
        .unwrap();
    runtime.wait(run).await.unwrap();
    // Then: the restored run keeps the project saved with its snapshot.
    assert_eq!(
        runtime
            .inspect_agent(run)
            .unwrap()
            .workspace
            .unwrap()
            .active_root,
        Some(started)
    );
}

#[tokio::test]
async fn followup_restores_legacy_oracle_chat_as_advisor() {
    for legacy in ["Oracle", "oracle"] {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("chat.sqlite3"),
            ..StorageConfig::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let answer = text_response("prior advice", FinishReason::Stop);
        let model = Arc::new(ScriptedModel::new([
            Ok(answer.clone()),
            Ok(text_response("new advice", FinishReason::Stop)),
        ]));
        let first = runtime(model.clone(), &config, &storage);
        let prior = first.delegate_background(
            Role::Advisor,
            "prior question".into(),
            RunConfig {
                name: Some(format!("chat:{legacy}:thread")),
                ..RunConfig::default()
            },
        );
        first.wait(prior).await.unwrap();
        let database = storage::Database::open(&config).unwrap();
        let record = database.run_context(&prior.to_string()).unwrap().unwrap();
        let mut descriptor: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
        descriptor["role"] = serde_json::json!(legacy);
        drop(first);
        let conn = rusqlite::Connection::open(&config.db_path).unwrap();
        conn.execute(
            "UPDATE run_contexts SET role = ?2, config_json = ?3, config_len = length(CAST(?3 AS BLOB)) WHERE run_id = ?1",
            rusqlite::params![prior.to_string(), legacy, descriptor.to_string()],
        )
        .unwrap();
        let runtime = runtime(model.clone(), &config, &storage);
        let view = runtime.run_context_view(prior).unwrap().unwrap();
        assert_eq!(view.role_name, legacy);
        let run = runtime
            .delegate_chat(
                "thread",
                Role::Advisor,
                "followup".into(),
                RunConfig::default(),
            )
            .unwrap();
        runtime.wait(run).await.unwrap();
        assert_eq!(
            model.observed().await[1],
            vec![user("prior question"), answer.message, user("followup")]
        );
        assert_eq!(
            runtime
                .list_agents()
                .iter()
                .find(|agent| agent.run_id == run)
                .unwrap()
                .role_name,
            "Advisor"
        );
    }
}
