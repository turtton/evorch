//! The links between a replaced group and its replacement, on a real database behind the single
//! writer.
use super::*;
use event_bus::QuestionPrompt;
use std::sync::Arc;
use storage::question_refs::AskExtras;
use workbench_protocol::handshake::WireLimits;
use workbench_protocol::namespaces::QuestionsReply;

struct Idle;
#[async_trait::async_trait]
impl runtime::AgentModel for Idle {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        Err(runtime::RuntimeError::RestartBusy)
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "idle".into()
    }
}

/// The conversation `lead`, saved with the root runs `run-1` and `run-2`.
struct Conversation {
    root: PathBuf,
    config: storage::StorageConfig,
    storage: storage::Storage,
    runtime: AgentRuntime,
    _dir: tempfile::TempDir,
}

impl Conversation {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        storage
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "lead".into(),
                project_id: Some("p1".into()),
                project_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            }])
            .unwrap();
        for run in ["run-1", "run-2"] {
            storage
                .handle()
                .upsert_run_context(&storage::RunContextRecord {
                    run_id: run.into(),
                    role: "Orchestrator".into(),
                    name: "chat:Orchestrator:lead".into(),
                    parent_run_id: None,
                    config_json: "{}".into(),
                    messages_json: "[]".into(),
                    checkpoints_json: "[]".into(),
                    terminal_phase: "Done".into(),
                    restorable: true,
                    updated_at_ns: 1,
                    host_inputs_json: "[]".into(),
                })
                .unwrap();
        }
        let bus = Arc::new(event_bus::EventBus::new(16));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Idle),
        );
        Self {
            root,
            config,
            storage,
            runtime,
            _dir: dir,
        }
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.db_path).unwrap()
    }

    fn database(&self) -> storage::Database {
        storage::Database::open(&self.config).unwrap()
    }

    /// `run` asks a group of two questions, replacing the group `supersedes`.
    fn ask(&self, nonce: &str, run: &str, supersedes: Option<&str>) -> Vec<UserQuestion> {
        let prompt = |heading: &str| QuestionPrompt {
            heading: heading.into(),
            body: "Which one?".into(),
            options: Vec::new(),
            blocking: false,
        };
        let questions = UserQuestion::new_group(
            nonce,
            run,
            run,
            "root",
            "Scope",
            5_000_000,
            vec![prompt("first"), prompt("second")],
        );
        self.storage
            .handle()
            .create_user_question_group(
                questions.clone(),
                Some(AskExtras {
                    asking_thread: "lead".into(),
                    caller_run: run.into(),
                    refs: Vec::new(),
                    supersedes: supersedes.map(Into::into),
                    wake: None,
                }),
            )
            .unwrap();
        questions
    }

    fn collect(&self) -> (Models, ReadSkips) {
        collect(
            &self.runtime,
            Some(&self.database()),
            &[(ProjectId::new("p1").unwrap(), self.root.clone())],
            &BTreeMap::new(),
            None,
        )
        .unwrap()
    }
}

/// The groups `replaced_by` and `replaces` of every question of `group`.
fn links(models: &Models, group: &str) -> Vec<(Option<String>, Option<String>)> {
    models
        .questions
        .values()
        .filter(|view| view.group.id.as_str() == group)
        .map(|view| {
            (
                view.group.superseded_by.as_ref().map(ToString::to_string),
                view.group
                    .replaces
                    .as_ref()
                    .map(|replaced| replaced.group.to_string()),
            )
        })
        .collect()
}

/// The listing a client would receive is one the protocol accepts.
fn assert_listing_is_valid(models: &Models) {
    let reply = QuestionsReply::Questions(Page {
        items: models.questions.values().cloned().collect(),
        next_cursor: None,
        snapshot_revision: Revision(0),
    });
    reply.validate(&WireLimits::default()).unwrap();
}

fn unreadable_questions(skips: &ReadSkips) -> Vec<String> {
    skips
        .announcements_after(&ReadSkips::default())
        .into_iter()
        .map(|skip| skip.detail)
        .collect()
}

// Given: a listing that read a group as pending / When: a replacement is committed before the
// links are applied / Then: none of it is applied or counted, and the next listing has both
#[test]
fn a_replacement_committed_during_a_listing_waits_for_the_next_one() {
    let conversation = Conversation::new();
    let old = conversation.ask("old", "run-1", None);
    let (before, _) = conversation.collect();
    let old_group = old[0].group_id.clone();
    let new_group = conversation.ask("new", "run-1", Some(&old_group))[0]
        .group_id
        .clone();

    // The new group was listed after the commit, the old one before it.
    let (mut mixed, _) = conversation.collect();
    for view in mixed.questions.values_mut() {
        view.group.superseded_by = None;
        view.group.replaces = None;
    }
    mixed.questions.extend(before.questions.clone());
    for mut models in [before, mixed] {
        let mut skips = ReadSkips::default();
        link_supersessions(&conversation.database(), &mut models, &mut skips).unwrap();
        assert!(
            models
                .questions
                .values()
                .all(|view| view.group.superseded_by.is_none() && view.group.replaces.is_none())
        );
        assert_eq!(unreadable_questions(&skips), Vec::<String>::new());
        assert_listing_is_valid(&models);
    }

    let (next, skips) = conversation.collect();
    assert_eq!(
        links(&next, &old_group),
        vec![(Some(new_group.clone()), None); 2]
    );
    assert_eq!(
        links(&next, &new_group),
        vec![(None, Some(old_group.clone())); 2]
    );
    let replaced = next
        .questions
        .values()
        .find_map(|view| view.group.replaces.as_ref())
        .unwrap();
    assert_eq!(replaced.asked_at, UnixMillis(5));
    assert_eq!(unreadable_questions(&skips), Vec::<String>::new());
    assert_listing_is_valid(&next);
}

// Given: a group of a later run replaced by one of an earlier run, and records that cannot be
// true / When: the listing is read / Then: the links follow the record, not the order of the
// runs, and each impossible record links nothing and is counted
#[test]
fn links_follow_the_record_and_an_impossible_one_is_counted() {
    let conversation = Conversation::new();
    let old = conversation.ask("old", "run-2", None);
    let old_group = old[0].group_id.clone();
    let ids: Vec<_> = old.iter().map(|question| question.id.clone()).collect();
    conversation
        .storage
        .handle()
        .bind_user_questions("run-2", "run-1", &ids)
        .unwrap();
    let new_group = conversation.ask("new", "run-1", Some(&old_group))[0]
        .group_id
        .clone();
    let selfish = conversation.ask("selfish", "run-1", None);
    conversation
        .sql()
        .execute(
            "INSERT INTO user_question_supersessions(old_first_question_id,new_first_question_id,\
             thread_id,replaced_created_at_ns,superseded_at_ns) VALUES (?1,?1,'lead',1,1)",
            [&selfish[0].id],
        )
        .unwrap();

    let (models, skips) = conversation.collect();
    assert_eq!(
        links(&models, &old_group),
        vec![(Some(new_group.clone()), None); 2]
    );
    assert_eq!(links(&models, &new_group), vec![(None, Some(old_group)); 2]);
    assert_eq!(links(&models, &selfish[0].group_id), vec![(None, None); 2]);
    assert_eq!(unreadable_questions(&skips), ["kind=question count=1"]);
    assert_listing_is_valid(&models);
}
