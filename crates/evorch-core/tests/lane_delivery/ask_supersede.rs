//! `ask_user` with `refs` and `supersedes` on the production core: every target is made the way a
//! run or a person makes it, and the model is scripted.
use super::*;
use storage::question_refs::{QuestionRefOrigin, QuestionRefTarget};
use workbench_protocol::commands::{AnswerUserQuestionGroup, QuestionGroupAnswer};
use workbench_protocol::namespaces::{ConversationQuery, ConversationReply, QuestionsCommand};
use workbench_protocol::queries::ReadCommittedHistory;
use workbench_protocol::views::{MessageContent, MessageRole};

const OTHER_LEAD: &str = "other-lead";

impl Core {
    /// Makes `run` call `name` once and returns what the call returned, failed or not.
    pub(super) async fn attempt(
        &mut self,
        run: RunId,
        call_id: &str,
        name: &str,
        input: Value,
    ) -> (bool, String) {
        self.script(run, tool(call_id, name, input), call_id);
        loop {
            if let Some((failed, output)) = self.outputs.get(call_id) {
                return (*failed, output.clone());
            }
            self.next_event().await;
        }
    }

    /// Sends `text` to `thread` the way a client does; returns the run that took it.
    pub(super) fn say(&self, thread: &str, submission: &str, text: &str) -> RunId {
        let ReplyPayload::Command(reply) = self.request(
            submission,
            RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(
                SendChat {
                    project: self.project(),
                    thread: ThreadId::new(thread).unwrap(),
                    submission_id: SubmissionId::new(submission).unwrap(),
                    composer_role: ComposerRole::Orchestrator,
                    text: text.into(),
                    skills: Vec::new(),
                    attachments: Vec::new(),
                    model_preference: None,
                    fork_seed: None,
                    thread_review: None,
                },
            ))),
        ) else {
            panic!("expected a command reply");
        };
        reply.run_id.unwrap().as_str().parse().unwrap()
    }

    pub(super) fn stored_group(&self, group_id: &str) -> Vec<event_bus::UserQuestion> {
        self.boot
            .runtime
            .user_question_group(group_id)
            .unwrap()
            .unwrap()
    }

    pub(super) fn database(&self) -> storage::Database {
        storage::Database::open(&self.boot.composition.storage).unwrap()
    }

    /// The person answers every question of `group` in `thread`.
    pub(super) fn answer_from_host(
        &self,
        thread: &str,
        group: &[event_bus::UserQuestion],
    ) -> ReplyResult {
        let answers = group
            .iter()
            .map(|question| QuestionGroupAnswer {
                question_id: QuestionId::new(&question.id).unwrap(),
                question_revision: workbench_protocol::wire::Revision(question.routing_revision),
                answer: ANSWER.into(),
            })
            .collect();
        let id = format!("answer-{}", group[0].group_id);
        self.backend
            .request(
                RequestEnvelope {
                    request_id: RequestId::new(&id).unwrap(),
                    session_id: SessionId::new("session").unwrap(),
                    body: RequestBody::Command(Command::Questions(
                        QuestionsCommand::AnswerUserQuestionGroup(AnswerUserQuestionGroup {
                            thread: ThreadId::new(thread).unwrap(),
                            group_id: QuestionGroupId::new(&group[0].group_id).unwrap(),
                            answers,
                        }),
                    )),
                },
                Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
            )
            .result
    }

    /// Adds one task to the plan of `run`'s conversation and returns its ID.
    pub(super) async fn planned_task(&mut self, run: RunId, call_id: &str) -> String {
        let output = self
            .call(
                run,
                call_id,
                "plan_update",
                json!({"expected_revision": 0, "operations": [
                    {"op": "add", "client_ref": "one", "title": "implement", "status": "pending"}
                ]}),
            )
            .await;
        let value: Value = serde_json::from_str(&output).unwrap();
        value["created"][0][1].as_str().unwrap().to_owned()
    }
}

pub(super) fn one_question(body: &str, refs: Option<&Value>, supersedes: Option<&str>) -> Value {
    let mut input = json!({"title": "Scope", "questions": [
        {"heading": "Scope", "body": body, "blocking": false}
    ]});
    if let Some(refs) = refs {
        input["refs"] = refs.clone();
    }
    if let Some(group) = supersedes {
        input["supersedes"] = group.into();
    }
    input
}

pub(super) fn group_of(output: &str) -> String {
    let value: Value = serde_json::from_str(output).unwrap();
    value["group_id"].as_str().unwrap().to_owned()
}

/// `output` with the IDs of its group replaced by fixed words.
pub(super) fn without_ids(core: &Core, output: &str) -> String {
    let group = core.stored_group(&group_of(output));
    let mut text = output.replace(&group[0].group_id, "<group>");
    for question in &group {
        text = text.replace(&question.id, "<question>");
    }
    text
}

pub(super) fn artifact(id: &str) -> Value {
    json!({"kind": "artifact", "id": id})
}

pub(super) fn report(lane: &runtime::lanes::LaneOpened, seq: u64) -> Value {
    json!({"kind": "lane_report", "lane_id": lane.lane_id, "seq": seq})
}

pub(super) fn pull_request(number: u64) -> Value {
    json!({"kind": "pull_request", "repo": "owner/repo", "number": number})
}

pub(super) fn run(run: RunId) -> Value {
    json!({"kind": "run", "run_id": run.to_string()})
}

pub(super) fn task(id: &str) -> Value {
    json!({"kind": "plan_task", "task_id": id})
}

impl World {
    pub(super) fn report_seq(&self, lane_id: &str) -> u64 {
        self.core.lane_detail(lane_id).latest_report.unwrap().seq.0
    }
}

/// R1: a conversation root names one target of every kind; they are stored in order, and the
/// tool result is the one of a call without them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_names_one_target_of_every_kind() {
    let mut world = World::open().await;
    let (lead, l1) = (world.lead, world.l1.lane_id.clone());
    let source = world.source.clone();
    world.core.link(&source, LEAD, fetched(9)).await;
    let task_id = world.core.planned_task(lead, "plan").await;
    let seq = world.report_seq(&l1);
    let refs = json!([
        report(&world.l1, seq),
        artifact(&world.png),
        pull_request(9),
        task(&task_id),
        run(world.l1.root_run_id),
    ]);

    let control = world
        .core
        .call(
            lead,
            "control",
            "ask_user",
            one_question("Which?", None, None),
        )
        .await;
    let named = world
        .core
        .call(
            lead,
            "named",
            "ask_user",
            one_question("Which?", Some(&refs), None),
        )
        .await;

    assert_eq!(
        without_ids(&world.core, &named),
        without_ids(&world.core, &control)
    );
    let db = world.core.database();
    let stored = db.question_group_refs(&group_of(&named)).unwrap();
    assert_eq!((stored.skipped, stored.beyond), (0, false));
    assert!(
        stored
            .refs
            .iter()
            .all(|r| r.origin == QuestionRefOrigin::Lead)
    );
    let targets: Vec<_> = stored.refs.into_iter().map(|r| r.target).collect();
    assert!(
        matches!(&targets[..], [
            QuestionRefTarget::LaneReport { lane_id, seq: found },
            QuestionRefTarget::Artifact { id, owner_thread },
            QuestionRefTarget::PullRequest { number: 9, .. },
            QuestionRefTarget::PlanTask { task_id: planned },
            QuestionRefTarget::Run { run_id },
        ] if *lane_id == l1
            && *found == seq
            && *id == world.png
            && *owner_thread == world.l1.thread_id
            && *planned == task_id
            && *run_id == world.l1.root_run_id.to_string()),
        "{targets:?}"
    );
    assert!(
        db.question_group_refs(&group_of(&control))
            .unwrap()
            .refs
            .is_empty()
    );
    let World { mut core, .. } = world;
    core.boot.shutdown().await.unwrap();
}

/// R3: what belongs to another conversation is refused by position and kind alone, and nothing
/// is created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_outside_the_conversation_creates_nothing() {
    let mut world = World::open().await;
    let lead = world.lead;
    let other = world.core.say(OTHER_LEAD, "other-1", "coordinate apart");
    world.core.phase(&[other], AgentRunPhase::Waiting).await;
    let l3 = open_lane(&world.core, other, "refs-l3");
    world
        .core
        .phase(&[l3.root_run_id], AgentRunPhase::Waiting)
        .await;
    let theirs = capture(&mut world.core, l3.root_run_id, "l3", &["other.html"]).await;
    world
        .core
        .call(
            l3.root_run_id,
            "report-l3",
            "lane_report",
            json!({"status": "ready", "summary": REPORT, "artifact_refs": []}),
        )
        .await;
    world.core.drive(OTHER_LEAD).await;
    let foreign_task = world.core.planned_task(other, "foreign-plan").await;
    let seq = world.report_seq(&l3.lane_id);

    let cases = [
        ("lane report", report(&l3, seq), "lane_report"),
        ("artifact", artifact(&theirs[0]), "artifact"),
        ("run", run(l3.root_run_id), "run"),
        // Only a managed lane's thread links it, not the asking one.
        ("pull request", pull_request(7), "pull_request"),
    ];
    for (name, named, kind) in cases {
        let input = one_question("Which?", Some(&json!([named])), None);
        let (failed, output) = world.core.attempt(lead, name, "ask_user", input).await;
        assert!(failed, "{name}");
        assert!(
            output.contains(&format!("ref_rejected: ref 1 ({kind}) is not in")),
            "{name}: {output}"
        );
        for value in [&l3.lane_id, &theirs[0], &l3.root_run_id.to_string()] {
            assert!(!output.contains(value.as_str()), "{name}: {output}");
        }
    }
    for (name, task_id) in [
        ("missing task", "no-such-task"),
        ("foreign task", &foreign_task),
    ] {
        let refs = json!([artifact(&world.png), task(task_id)]);
        let input = one_question("Which?", Some(&refs), None);
        let (failed, output) = world.core.attempt(lead, name, "ask_user", input).await;
        assert!(failed, "{name}");
        assert!(
            output.contains("invalid_request: plan_task ref 2 cannot be used"),
            "{name}: {output}"
        );
        assert!(!output.contains(task_id), "{name}: {output}");
    }
    assert!(
        world
            .core
            .boot
            .runtime
            .user_answers(lead)
            .unwrap()
            .is_empty()
    );
    let World { mut core, .. } = world;
    core.boot.shutdown().await.unwrap();
}

/// R4: a delegated run may name nothing and replace nothing; its plain question is unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delegated_run_cannot_name_refs_or_replace() {
    let mut world = World::open().await;
    let root = world.l1.root_run_id;
    let named = json!([artifact(&world.png)]);
    world.core.model.unstarted.lock().unwrap().push((
        "refused-worker-marker".into(),
        VecDeque::from([
            tool(
                "sub-refs",
                "ask_user",
                one_question("A?", Some(&named), None),
            ),
            tool(
                "sub-supersedes",
                "ask_user",
                one_question("B?", None, Some("qgroup-none")),
            ),
            tool("sub-plain", "ask_user", one_question("C?", None, None)),
        ]),
    ));
    world
        .core
        .call(
            root,
            "delegate-refused",
            "delegate",
            json!({"target": {"role": "worker"}, "prompt": "refused-worker-marker", "background": true}),
        )
        .await;

    let plain = world.core.returned("sub-plain").await;
    for call in ["sub-refs", "sub-supersedes"] {
        let (failed, output) = &world.core.outputs[call];
        assert!(failed, "{call}");
        assert!(
            output.contains("available only to a conversation or lane root"),
            "{call}: {output}"
        );
    }
    let group = world.core.stored_group(&group_of(&plain));
    assert_eq!(
        serde_json::from_str::<Value>(&without_ids(&world.core, &plain)).unwrap(),
        json!({"group_id": "<group>", "questions": [{
            "question_id": "<question>", "status": "pending", "blocking": false,
            "delivery": "Your Orchestrator parent will answer or ask the user."
        }]})
    );
    let worker = group[0].run_id.parse().unwrap();
    assert_eq!(
        world.core.boot.runtime.user_answers(worker).unwrap().len(),
        1
    );
    let World { mut core, .. } = world;
    core.boot.shutdown().await.unwrap();
}

/// R8: a replacement outlives a restart. The closed group, although it was blocking, takes no
/// answer and does not keep the run from finishing; the open one is answered and delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_group_stays_closed_after_a_restart() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let mut blocking = one_question("Which?", None, None);
    blocking["questions"][0]["blocking"] = true.into();
    let old = group_of(&core.call(lead, "old", "ask_user", blocking).await);
    let input = one_question("Which of the two?", None, Some(&old));
    let new = group_of(&core.call(lead, "new", "ask_user", input).await);

    // Everything that holds the storage goes with the old core.
    let Core {
        mut boot,
        backend,
        events,
        _dir,
        ..
    } = core;
    boot.shutdown().await.unwrap();
    drop((events, backend, boot));
    let root = _dir.path().canonicalize().unwrap();
    let model = Arc::new(Model::default());
    let boot = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root,
            ownership_root: _dir.sockets().to_path_buf(),
        },
        TestSeams {
            model: model.clone(),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut core = Core::over(_dir, boot, model);
    let run = core.say(LEAD, "after-restart", "continue");
    core.phase(&[run], AgentRunPhase::Waiting).await;

    let closed = core.stored_group(&old);
    assert!(closed[0].cancelled && closed[0].answer.is_none());
    let ReplyResult::Error(refused) = core.answer_from_host(LEAD, &closed) else {
        panic!("a replaced group takes no answer");
    };
    assert_eq!(refused.code, workbench_protocol::ErrorCode::Conflict);
    assert!(refused.message.contains("cancelled"), "{refused:?}");

    let open = core.stored_group(&new);
    let answered = core.answer_from_host(LEAD, &open);
    assert!(matches!(answered, ReplyResult::Success(_)), "{answered:?}");
    core.finish(run).await;
    assert!(core.saw(run, ANSWER), "the answer reached the run");
    core.boot.shutdown().await.unwrap();
}

/// A lead registers a decision with a ref and replaces it. The host hands back IDs only and
/// never puts the decision's text into the lead's input again, so a later turn can name it
/// without restating it. What a real model writes in chat is not judged here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revised_decision_returns_to_the_lead_as_ids_only() {
    const TEXTS: [&str; 2] = ["first-decision-body", "revised-decision-body"];
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let refs = json!([task(&core.planned_task(lead, "plan").await)]);
    let input = one_question(TEXTS[0], Some(&refs), None);
    let old = group_of(&core.call(lead, "old", "ask_user", input).await);
    let input = one_question(TEXTS[1], Some(&refs), Some(&old));
    let new = group_of(&core.call(lead, "new", "ask_user", input).await);
    core.call(lead, "later", "plan_read", json!({"view": "tree"}))
        .await;
    core.phase(&[lead], AgentRunPhase::Waiting).await;

    assert!(core.stored_group(&old)[0].cancelled);
    assert!(!core.stored_group(&new)[0].cancelled);
    let db = core.database();
    assert_eq!(db.question_group_refs(&new).unwrap().refs.len(), 1);

    let last = core.model.texts.lock().unwrap()[&lead.to_string()]
        .last()
        .unwrap()
        .clone();
    let messages: Vec<Message> = serde_json::from_str(&last).unwrap();
    // Everything but the lead's own calls: results, notices and user input.
    let (own_calls, from_host): (Vec<_>, Vec<_>) = messages
        .iter()
        .flat_map(|message| &message.content)
        .partition(|block| matches!(block, ContentBlock::ToolUse { .. }));
    let own_calls = serde_json::to_string(&own_calls).unwrap();
    let from_host = serde_json::to_string(&from_host).unwrap();
    for text in TEXTS {
        assert!(own_calls.contains(text), "{text}");
        assert!(!from_host.contains(text), "{text}: {from_host}");
    }
    for group in [&old, &new] {
        assert!(from_host.contains(group.as_str()), "{group}: {from_host}");
    }

    // The lead then speaks of the decision by its reference. The committed history, which a
    // client reads, keeps it, and no row outside the tool rows carries either text.
    let utterance = format!("Still waiting on decision \"Scope\" ({new}).");
    let said = ContentBlock::Text {
        text: utterance.clone(),
    };
    core.script(lead, said, "report");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let query = ConversationQuery::ReadCommittedHistory(ReadCommittedHistory {
        direction: Default::default(),
        thread: ThreadId::new(LEAD).unwrap(),
        run: None,
        page: Default::default(),
    });
    let ReplyPayload::Query(QueryReply::Conversation(ConversationReply::CommittedHistory(page))) =
        core.request("history", RequestBody::Query(Query::Conversation(query)))
    else {
        panic!("expected the committed history");
    };
    let spoken: Vec<_> = page
        .items
        .iter()
        .filter(|row| row.role != MessageRole::Tool)
        .collect();
    assert!(
        spoken.iter().any(|row| row.role == MessageRole::Assistant
            && matches!(&row.content, MessageContent::Inline { text } if *text == utterance)),
        "{spoken:?}"
    );
    for row in spoken {
        let MessageContent::Inline { text } = &row.content else {
            panic!("a short row stays inline: {row:?}");
        };
        assert!(TEXTS.iter().all(|body| !text.contains(body)), "{row:?}");
    }
    core.boot.shutdown().await.unwrap();
}

/// R9: a lane root's group with eight refs reaches its lead exactly as one without.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lane_group_with_refs_is_listed_and_answered_like_one_without() {
    let mut world = World::open().await;
    let (lead, root, lane) = (world.lead, world.l1.root_run_id, world.l1.lane_id.clone());
    let more = capture(&mut world.core, root, "more", &["other.html", "shot.png"]).await;
    let task_id = world.core.planned_task(root, "lane-plan").await;
    let seq = world.report_seq(&lane);
    let refs = json!([
        artifact(&world.png),
        artifact(&world.html),
        artifact(&more[0]),
        artifact(&more[1]),
        report(&world.l1, seq),
        pull_request(7),
        run(root),
        task(&task_id),
    ]);
    let control = world
        .core
        .call(
            root,
            "control",
            "ask_user",
            one_question("Which?", None, None),
        )
        .await;
    let named = world
        .core
        .call(
            root,
            "named",
            "ask_user",
            one_question("Which?", Some(&refs), None),
        )
        .await;
    assert_eq!(
        without_ids(&world.core, &named),
        without_ids(&world.core, &control)
    );
    let db = world.core.database();
    assert_eq!(
        db.question_group_refs(&group_of(&named))
            .unwrap()
            .refs
            .len(),
        8
    );

    let listed = world
        .core
        .call(lead, "listed", "lane_questions", json!({}))
        .await;
    let listed: Value = serde_json::from_str(&listed).unwrap();
    let shown = |output: &str| {
        let question = world.core.stored_group(&group_of(output)).remove(0);
        let entry = listed["questions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry.to_string().contains(&question.id))
            .unwrap_or_else(|| panic!("{listed}"));
        entry
            .to_string()
            .replace(&question.group_id, "<group>")
            .replace(&question.id, "<question>")
            .replace(&question.created_at_ns.to_string(), "<at>")
    };
    assert_eq!(shown(&named), shown(&control));

    let mut answers = Vec::new();
    for (call, output) in [("answer-control", &control), ("answer-named", &named)] {
        let question = world.core.stored_group(&group_of(output)).remove(0);
        let answered = world
            .core
            .call(
                lead,
                call,
                "lane_answer",
                json!({
                    "group_id": question.group_id,
                    "management_revision": question.management_revision.unwrap(),
                    "routing_revision": question.routing_revision,
                    "operation_id": call,
                    "action": {"kind": "answer", "answers": [{"question_id": question.id, "text": ANSWER}]},
                }),
            )
            .await;
        answers.push(
            answered
                .replace(&question.group_id, "<group>")
                .replace(&question.id, "<question>")
                .replace(&question.created_at_ns.to_string(), "<at>"),
        );
    }
    assert_eq!(answers[0], answers[1]);
    let World { mut core, .. } = world;
    core.boot.shutdown().await.unwrap();
}
