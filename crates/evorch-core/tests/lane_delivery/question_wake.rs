//! What woke the lead before a question, as the screen reads it on the production core. The
//! wake sources are real lane reports taken into one turn; SQL only breaks rows. Every context
//! read goes through the desktop and the Web boundary, which must agree.
use super::*;
use workbench_protocol::QuestionWakeView;

const REPORTS: u64 = 12;

/// Returns once `run` has ended the turn that answers a prompt sent here, and so every turn for
/// what was sent before. [`Core::call`] returns when the tool has completed, while its turn is
/// still open; a run stopped there restores an unfinished turn and its period reads incomplete.
async fn end_turns(core: &mut Core, run: RunId) {
    const PROMPT: &str = "end your turn";
    core.boot.runtime.send_message(run, PROMPT.into()).unwrap();
    loop {
        let EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
            run_id,
            context_len,
        }) = core.next_event().await.kind
        else {
            continue;
        };
        if run_id != run.to_string() {
            continue;
        }
        // An earlier turn's event may still be queued: its history ends before the prompt.
        let sent = core.model.texts.lock().unwrap()[&run_id].last().cloned();
        let sent: Vec<Value> = serde_json::from_str(&sent.unwrap()).unwrap();
        let asked = sent
            .iter()
            .filter(|message| message["role"] != "system")
            .position(|message| message.to_string().contains(PROMPT));
        if asked.is_some_and(|at| context_len > at as u64 + 1) {
            return;
        }
    }
}

/// Stops the lead, has L1 report [`REPORTS`] times and continues it, so that one delivery
/// brings it every report; it asks with `input` once it reads them. Returns the group.
async fn ask_after_reports(world: &mut World, input: Value) -> String {
    let lead = world.lead;
    let root = world.l1.root_run_id;
    end_turns(&mut world.core, lead).await;
    world
        .core
        .boot
        .runtime
        .stop(lead, runtime::StopScope::SelfOnly)
        .unwrap();
    world.core.phase(&[lead], AgentRunPhase::Stopped).await;
    // One turn of the lane root makes every report, so only one message of a person reaches it.
    let mut reports = (0..REPORTS).map(|n| {
        // A report of a new artifact is a new notice; repeating a revision is not.
        let report = json!({"status": "ready", "summary": format!("wake report #{n};"),
            "artifact_refs": [], "artifact_revision": {"kind": "commit_sha",
                "value": format!("{n:040x}")}});
        tool(&format!("wake-{n}"), "lane_report", report)
    });
    let first = reports.next().unwrap();
    world
        .core
        .model
        .queued
        .lock()
        .unwrap()
        .insert(root.to_string(), reports.collect());
    world.core.script(root, first, "report");
    world.core.returned(&format!("wake-{}", REPORTS - 1)).await;
    // Every report has its reference line, which names its commit; a detail line with the summary
    // may not fit the delivery page.
    world.core.model.on_sight.lock().unwrap().push((
        lead.to_string(),
        format!("{:040x}", REPORTS - 1),
        tool("ask-woken", "ask_user", input),
    ));
    let ReplyPayload::Command(_) = world.core.request(
        "continue",
        RequestBody::Command(Command::Conversation(ConversationCommand::ContinueChat(
            workbench_protocol::commands::ContinueChat {
                project: world.core.project(),
                thread: ThreadId::new(LEAD).unwrap(),
                composer_role: ComposerRole::Orchestrator,
                model_preference: None,
            },
        ))),
    ) else {
        panic!("expected a command reply");
    };
    world.core.drive(LEAD).await;
    let group = group_of(&world.core.returned("ask-woken").await);
    // The woken turn ends here, so what is asked next belongs to a period nothing woke.
    world.core.phase(&[lead], AgentRunPhase::Waiting).await;
    group
}

fn origins(view: &QuestionGroupContextView) -> Vec<QuestionRefOrigin> {
    view.refs.iter().map(|reference| reference.origin).collect()
}

fn counts(omitted: u32, total: u32, overflow: bool, incomplete: bool) -> Option<QuestionWakeView> {
    Some(QuestionWakeView {
        omitted,
        total,
        overflow,
        incomplete,
    })
}

/// The group's rows and counts, put aside and put back around one change.
struct Saved<'a> {
    world: &'a World,
    first: String,
}

impl<'a> Saved<'a> {
    fn of(world: &'a World, group: &str) -> Self {
        let first = world.core.stored_group(group)[0].id.clone();
        for (copy, table) in [
            ("kept_refs", "user_question_refs"),
            ("kept_wake", "user_question_wake"),
        ] {
            world
                .broken(|db| {
                    db.execute_batch(&format!("CREATE TABLE {copy} AS SELECT * FROM {table}"))
                })
                .unwrap();
        }
        Self { world, first }
    }

    /// Runs `sql` with the group's first question as `?1`.
    fn change(&self, sql: &str) {
        self.world.core.change_rows(sql, [&self.first]);
    }

    fn restore(&self) {
        self.world
            .broken(|db| {
                db.execute_batch(
                    "DELETE FROM user_question_refs; DELETE FROM user_question_wake;
                     INSERT INTO user_question_refs SELECT * FROM kept_refs;
                     INSERT INTO user_question_wake SELECT * FROM kept_wake;",
                )
            })
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_widest_group_reads_whole_and_broken_counts_never_look_complete() {
    let mut world = World::open().await;
    let lead = world.lead;
    let (l1, l2) = (world.l1.root_run_id, world.l2.root_run_id);
    let plan = world
        .core
        .call(
            lead,
            "plan",
            "plan_update",
            json!({"expected_revision": 0, "operations": (0..4).map(|n| json!({
                "op": "add", "client_ref": format!("t{n}"), "title": format!("task {n}"),
                "status": "pending"
            })).collect::<Vec<_>>()}),
        )
        .await;
    let plan: Value = serde_json::from_str(&plan).unwrap();
    // Report 1 woke the lead in an earlier period; the next one is report 2.
    let woke = report(&world.l1, 12);
    let mut named = vec![woke];
    named.extend((0..4).map(|at| task(plan["created"][at][1].as_str().unwrap())));
    named.extend([run(l1), run(l2), report(&world.l1, 1)]);
    let refs = Value::Array(named);
    let group = ask_after_reports(&mut world, one_question("Which?", Some(&refs), None)).await;

    let view = world.core.group_context(LEAD, &group).await;
    use QuestionRefOrigin::{Lead, LeadAndWake, Wake};
    let mut expected = vec![LeadAndWake];
    expected.extend([Lead; 7]);
    expected.extend([Wake; 8]);
    assert_eq!(origins(&view), expected);
    assert_eq!(
        (view.unreadable_refs, view.wake),
        (0, counts(3, 12, false, false))
    );
    let listed: Vec<u64> = view.refs[8..]
        .iter()
        .map(|reference| match &reference.claim {
            QuestionRefClaim::LaneReport { seq, .. } => seq.0,
            other => panic!("a report was expected: {other:?}"),
        })
        .collect();
    // The wake refs follow the order of the reference lines the lead read (a detail line may not
    // fit the page); report `n` is number `n + 2` of the lane.
    let read = world.core.model.texts.lock().unwrap()[&lead.to_string()]
        .last()
        .unwrap()
        .clone();
    let mut presented: Vec<u64> = (0..REPORTS).collect();
    presented.sort_by_key(|n| read.find(&format!("{n:040x}")).unwrap());
    presented.retain(|n| *n + 2 != 12);
    presented.truncate(8);
    assert_eq!(listed, presented.iter().map(|n| n + 2).collect::<Vec<_>>());
    assert_eq!(
        resolved(&view.refs[8..9]),
        [format!("wake report #{};", presented[0])]
    );

    // The stored question and its listing say nothing about what woke the lead: the same refs
    // asked in a period that nothing woke read the same.
    let control = group_of(
        &world
            .core
            .call(
                lead,
                "control",
                "ask_user",
                one_question("Which?", Some(&refs), None),
            )
            .await,
    );
    let plain = world.core.group_context(LEAD, &control).await;
    assert_eq!(origins(&plain), [Lead; 8]);
    assert_eq!(plain.wake, None);
    let stored = |core: &Core, group: &str| {
        let question = core.stored_group(group).remove(0);
        serde_json::to_string(&question)
            .unwrap()
            .replace(&question.group_id, "<group>")
            .replace(&question.id, "<question>")
            .replace(&question.created_at_ns.to_string(), "<at>")
    };
    assert_eq!(stored(&world.core, &group), stored(&world.core, &control));

    let saved = Saved::of(&world, &group);
    let read = async || world.core.group_context(LEAD, &group).await;
    let summary = "user_question_wake SET";
    let of_group = "WHERE first_question_id = ?1";

    // Counts that cannot be read, are missing, or do not add up with every row shown.
    for (change, incomplete) in [
        (format!("UPDATE {summary} total = 'x' {of_group}"), false),
        (format!("DELETE FROM user_question_wake {of_group}"), false),
        (
            format!("UPDATE {summary} total = 0, omitted = 0 {of_group}"),
            false,
        ),
        (format!("UPDATE {summary} total = 100 {of_group}"), false),
        (
            format!("UPDATE {summary} total = 100, incomplete = 1 {of_group}"),
            true,
        ),
        (
            format!("UPDATE {summary} total = 3, incomplete = 1 {of_group}"),
            true,
        ),
    ] {
        saved.change(&change);
        let view = read().await;
        assert_eq!(view.wake, counts(0, 9, true, incomplete), "{change}");
        assert_eq!(view.unreadable_refs, 1, "{change}");
        assert_eq!(origins(&view), expected, "{change}");
        saved.restore();
    }
    for (change, wake) in [
        (
            format!("UPDATE {summary} total = 13, overflow = 1 {of_group}"),
            counts(3, 13, true, false),
        ),
        (
            format!("UPDATE {summary} incomplete = 1 {of_group}"),
            counts(3, 12, false, true),
        ),
    ] {
        saved.change(&change);
        assert_eq!(read().await.wake, wake, "{change}");
        saved.restore();
    }

    // A row that cannot be shown is counted, and the stored counts still cover what is shown.
    for (change, shown) in [
        (
            "UPDATE user_question_refs SET target = '{\"run_id\":5}', kind = 'run' \
             WHERE first_question_id = ?1 AND position = 8",
            15,
        ),
        (
            "UPDATE user_question_refs SET kind = 'artifact', \
             target = '{\"id\":\"a\",\"owner_thread\":\"t\"}' \
             WHERE first_question_id = ?1 AND position = 9",
            15,
        ),
        (
            "UPDATE user_question_refs SET kind = 'reminder', target = '{\"id\":\"r\"}' \
             WHERE first_question_id = ?1 AND position = 1",
            15,
        ),
        // A ninth wake row, within the rows that are read.
        (
            "UPDATE user_question_refs SET origin = 'wake' \
             WHERE first_question_id = ?1 AND position = 5",
            15,
        ),
    ] {
        saved.change(change);
        let view = read().await;
        assert_eq!(
            (view.refs.len(), view.unreadable_refs),
            (shown, 1),
            "{change}"
        );
        assert_eq!(view.wake, counts(3, 12, false, false), "{change}");
        saved.restore();
    }
    // A seventeenth row is neither shown nor counted.
    saved.change(
        "INSERT INTO user_question_refs(first_question_id,position,kind,target,origin) \
         SELECT ?1,16,kind,target,origin FROM user_question_refs \
         WHERE first_question_id = ?1 AND position = 15",
    );
    let view = read().await;
    assert_eq!((view.refs.len(), view.unreadable_refs), (16, 0));
    assert_eq!(view.wake, counts(3, 12, false, false));
    saved.restore();

    // A period that nothing woke but that lost its past stores counts without rows.
    let first = world.core.stored_group(&control)[0].id.clone();
    world.core.change_rows(
        "INSERT INTO user_question_wake(first_question_id,omitted,total,overflow,incomplete) \
         VALUES (?1,0,0,0,1)",
        [&first],
    );
    let view = world.core.group_context(LEAD, &control).await;
    assert_eq!(
        (view.unreadable_refs, view.wake),
        (0, counts(0, 0, false, true))
    );
    world.core.change_rows(
        "UPDATE user_question_wake SET total = 100 WHERE first_question_id = ?1",
        [&first],
    );
    let view = world.core.group_context(LEAD, &control).await;
    assert_eq!(
        (view.unreadable_refs, view.wake),
        (1, counts(0, 0, true, true))
    );

    // Nor do the answers the model reads differ between the woken group and the one nothing woke.
    for group in [&group, &control] {
        let question = world.core.stored_group(group);
        let answered = world.core.answer_from_host(LEAD, &question);
        assert!(matches!(answered, ReplyResult::Success(_)), "{answered:?}");
    }
    let answers = world
        .core
        .call(lead, "answers", "user_answers", json!({}))
        .await;
    let answers: Value = serde_json::from_str(&answers).unwrap();
    let entry = |group: &str| {
        let question = world.core.stored_group(group).remove(0);
        let entries = answers["questions"]
            .as_array()
            .unwrap_or_else(|| answers.as_array().expect("a list of questions"));
        entries
            .iter()
            .find(|entry| entry.to_string().contains(&question.id))
            .unwrap_or_else(|| panic!("{answers}"))
            .to_string()
            .replace(&question.group_id, "<group>")
            .replace(&question.id, "<question>")
            .replace(&question.created_at_ns.to_string(), "<at>")
    };
    assert_eq!(entry(&group), entry(&control));
    world.shutdown().await;
}

/// The person's view of the wake references of `group`, one word each.
async fn wake_refs(world: &World, group: &str) -> Vec<String> {
    let view = world.core.group_context(LEAD, group).await;
    resolved(&view.refs[8..11])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_reference_is_judged_again_at_every_read() {
    let mut world = World::open().await;
    let (lead, root) = (world.lead, world.l1.root_run_id);
    let plan = world.core.planned_task(lead, "plan").await;
    let scheduled = async |world: &mut World, run: RunId, call: &str, body: &str| {
        let input = json!({"body": body, "after": "24h"});
        let output = world.core.call(run, call, "schedule_reminder", input).await;
        let value: Value = serde_json::from_str(&output).unwrap();
        value["id"].as_str().unwrap().to_owned()
    };
    let elsewhere = world.core.say("other-lead", "elsewhere", "coordinate");
    world.core.phase(&[elsewhere], AgentRunPhase::Waiting).await;
    let note = "another conversation's note";
    let own = scheduled(&mut world, lead, "own", "check the build\nand the logs").await;
    let foreign = scheduled(&mut world, elsewhere, "foreign", note).await;
    // Eight named refs, so that the wake refs start at position 8.
    let mut named = vec![task(&plan), run(root), report(&world.l1, 1)];
    named.extend([run(world.l2.root_run_id), run(lead), artifact(&world.png)]);
    named.extend([artifact(&world.html), report(&world.l1, 12)]);
    let refs = Value::Array(named);
    let group = ask_after_reports(&mut world, one_question("Which?", Some(&refs), None)).await;
    let first = world.core.stored_group(&group)[0].id.clone();
    // The first three wake rows become one of each kind.
    let point = |world: &World, position: u32, kind: &str, target: Value| {
        world.core.change_rows(
            "UPDATE user_question_refs SET kind = ?3, target = ?4 \
             WHERE first_question_id = ?1 AND position = ?2",
            rusqlite::params![first, position, kind, target.to_string()],
        );
    };
    point(&world, 9, "run", json!({"run_id": root.to_string()}));
    point(&world, 10, "reminder", json!({"id": own}));

    let intact = wake_refs(&world, &group).await;
    let run_of_l1 = format!("run of {}", world.l1.thread_id);
    assert_eq!(intact[1..], [run_of_l1.clone(), "check the build".into()]);
    assert!(intact[0].starts_with("wake report #"), "{intact:?}");

    point(&world, 10, "reminder", json!({"id": foreign}));
    assert_eq!(wake_refs(&world, &group).await[2], "NotFound");
    point(&world, 10, "reminder", json!({"id": own}));
    world.execute("DELETE FROM reminders WHERE id = ?1", [&own]);
    assert_eq!(wake_refs(&world, &group).await[2], "NotFound");

    point(&world, 9, "run", json!({"run_id": elsewhere.to_string()}));
    assert_eq!(wake_refs(&world, &group).await[1], "NotFound");
    point(&world, 9, "run", json!({"run_id": root.to_string()}));

    let revision = world.detail().await.summary.management_revision;
    world.manage("detach", revision, LaneManagementAction::Detach);
    assert_eq!(
        wake_refs(&world, &group).await[..2],
        ["NotFound", "NotFound"]
    );
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_period_that_a_restart_cut_reads_incomplete_and_its_group_is_answerable() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    // The lead waits for a blocking answer when the core stops, so its period stays open.
    let mut blocking = one_question("Which first?", None, None);
    blocking["questions"][0]["blocking"] = json!(true);
    core.call(lead, "blocking", "ask_user", blocking).await;

    let mut core = restarted(core).await;
    core.model.scripted.lock().unwrap().insert(
        lead.to_string(),
        tool("cut", "ask_user", one_question("Which?", None, None)),
    );
    assert_eq!(core.say(LEAD, "again", "continue"), lead);
    let group = group_of(&core.returned("cut").await);

    let view = core.group_context(LEAD, &group).await;
    assert!(view.refs.is_empty());
    assert_eq!(
        (view.unreadable_refs, view.wake),
        (0, counts(0, 0, false, true))
    );
    let answered = core.answer_from_host(LEAD, &core.stored_group(&group));
    assert!(matches!(answered, ReplyResult::Success(_)), "{answered:?}");
    core.boot.shutdown().await.unwrap();
}
