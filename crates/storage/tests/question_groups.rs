//! Questions asked together are answered together: a group answer commits for every
//! member or for none, one of two competing answers wins as a whole, and questions
//! stored in the format from before groups are isolated, never mistaken for a group.
use event_bus::{AnswerOrigin, QuestionPrompt, UserQuestion};
use storage::{
    Database, GroupAnswerItem, GroupAnswered, Storage, StorageConfig, StorageError, StorageHandle,
};

struct Fixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    database: Database,
    path: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("groups.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let database = Database::open(&config).unwrap();
    Fixture {
        path: config.db_path.clone(),
        _dir: dir,
        storage,
        database,
    }
}

fn host() -> AnswerOrigin {
    AnswerOrigin::Host {
        channel: Default::default(),
    }
}

/// One `ask_user` call of three questions by `run`.
fn trio(nonce: &str, run: &str) -> Vec<UserQuestion> {
    UserQuestion::new_group(
        nonce,
        run,
        run,
        "chat:Worker:thread-1",
        "Plan the release",
        1,
        ["target", "rollout", "notice"]
            .into_iter()
            .map(|heading| QuestionPrompt {
                heading: heading.into(),
                body: format!("Decide the {heading}"),
                options: vec![],
                blocking: true,
            })
            .collect(),
    )
}

fn answers(group: &[UserQuestion], texts: &[&str]) -> Vec<GroupAnswerItem> {
    group
        .iter()
        .zip(texts)
        .map(|(question, text)| GroupAnswerItem {
            question_id: question.id.clone(),
            answer: (*text).into(),
            expected_routing_revision: None,
        })
        .collect()
}

fn stored(database: &Database, group: &[UserQuestion]) -> Vec<Option<String>> {
    group
        .iter()
        .map(|q| database.user_question(&q.id).unwrap().unwrap().answer)
        .collect()
}

#[test]
fn a_malformed_submission_changes_no_member() {
    let f = fixture();
    let group = trio("a", "run-1");
    f.storage
        .handle()
        .create_user_questions(group.clone())
        .unwrap();
    let gid = group[0].group_id.clone();
    let handle = f.storage.handle();
    let submit =
        |items: &[GroupAnswerItem]| handle.answer_user_question_group(&gid, items, &host(), &[]);

    let ok = answers(&group, &["Production", "Canary", "#release"]);
    let mut missing = ok.clone();
    missing.pop();
    let mut extra = ok.clone();
    extra.push(GroupAnswerItem {
        question_id: "question-unknown-0".into(),
        answer: "x".into(),
        expected_routing_revision: None,
    });
    let mut duplicate = ok.clone();
    duplicate[2].question_id = duplicate[1].question_id.clone();
    // The failing member is the last one: nothing before it may stay behind.
    let mut blank_last = ok.clone();
    blank_last[2].answer = "   ".into();
    let mut long_last = ok.clone();
    long_last[2].answer = "x".repeat(storage::MAX_USER_ANSWER_BYTES + 1);
    let mut other_group = ok.clone();
    other_group[2].question_id = "question-zzz-0".into();

    for (name, items) in [
        ("missing", missing),
        ("extra", extra),
        ("duplicate", duplicate),
        ("blank last", blank_last),
        ("too long last", long_last),
        ("a question of another group", other_group),
    ] {
        assert!(submit(&items).is_err(), "{name} was accepted");
        assert_eq!(stored(&f.database, &group), [None, None, None], "{name}");
    }
    assert!(
        handle
            .answer_user_question_group("qgroup-nope", &ok, &host(), &[])
            .is_err()
    );
    assert_eq!(stored(&f.database, &group), [None, None, None]);

    // The same submission, well formed, then goes through whole, in any order.
    let mut reversed = ok.clone();
    reversed.reverse();
    assert!(matches!(submit(&reversed), Ok(GroupAnswered::Saved(_))));
    assert_eq!(
        stored(&f.database, &group),
        [
            Some("Production".into()),
            Some("Canary".into()),
            Some("#release".into())
        ]
    );
}

#[test]
fn a_repeat_is_not_new_and_a_different_answer_is_refused() {
    let f = fixture();
    let group = trio("b", "run-1");
    f.storage
        .handle()
        .create_user_questions(group.clone())
        .unwrap();
    let gid = group[0].group_id.clone();
    let handle = f.storage.handle();
    let first = answers(&group, &["a", "b", "c"]);
    assert!(matches!(
        handle.answer_user_question_group(&gid, &first, &host(), &[]),
        Ok(GroupAnswered::Saved(_))
    ));
    assert!(matches!(
        handle.answer_user_question_group(&gid, &first, &host(), &[]),
        Ok(GroupAnswered::Repeated(_))
    ));
    let different = answers(&group, &["a", "b", "other"]);
    assert!(matches!(
        handle.answer_user_question_group(&gid, &different, &host(), &[]),
        Err(StorageError::QuestionAlreadyAnswered)
    ));
    assert_eq!(
        stored(&f.database, &group),
        [Some("a".into()), Some("b".into()), Some("c".into())]
    );
}

#[test]
fn of_two_competing_answers_one_group_wins_as_a_whole() {
    for round in 0..8 {
        let f = fixture();
        let group = trio(&format!("race{round}"), "run-1");
        f.storage
            .handle()
            .create_user_questions(group.clone())
            .unwrap();
        let gid = group[0].group_id.clone();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let run = |texts: [&'static str; 3]| {
            let handle: StorageHandle = f.storage.handle();
            let barrier = barrier.clone();
            let items = answers(&group, &texts);
            let gid = gid.clone();
            std::thread::spawn(move || {
                barrier.wait();
                handle.answer_user_question_group(&gid, &items, &host(), &[])
            })
        };
        let left = run(["l1", "l2", "l3"]);
        let right = run(["r1", "r2", "r3"]);
        let results = [left.join().unwrap(), right.join().unwrap()];
        let winners = results
            .iter()
            .filter(|r| matches!(r, Ok(GroupAnswered::Saved(_))))
            .count();
        assert_eq!(winners, 1, "round {round}: {results:?}");
        assert!(
            results
                .iter()
                .any(|r| matches!(r, Err(StorageError::QuestionAlreadyAnswered))),
            "round {round}: {results:?}"
        );
        let texts = stored(&f.database, &group);
        let side = texts[0].as_deref().unwrap().chars().next().unwrap();
        for (slot, text) in texts.iter().enumerate() {
            assert_eq!(
                text.as_deref(),
                Some(format!("{side}{}", slot + 1).as_str()),
                "round {round}: the members hold answers of two different submissions"
            );
        }
    }
}

#[test]
fn questions_of_the_old_format_are_isolated_and_only_pending_ones_are_reported() {
    let f = fixture();
    let group = trio("new", "run-1");
    f.storage
        .handle()
        .create_user_questions(group.clone())
        .unwrap();
    // Rows as they were written before groups: no group ID in the payload.
    let sql = rusqlite::Connection::open(&f.path).unwrap();
    for (id, answered, cancelled) in [
        ("question-old-pending-0", 0, 0),
        ("question-old-answered-0", 1, 0),
        ("question-old-cancelled-0", 0, 1),
    ] {
        let payload = serde_json::json!({
            "id": id, "run_id": "run-1", "root_run_id": "run-1",
            "root_name": "chat:Worker:thread-1", "recipient_run_ids": [],
            "title": "old question", "options": [], "blocking": true,
            "answer": if answered == 1 { serde_json::json!("done") } else { serde_json::Value::Null },
            "answer_origin": null, "cancelled": cancelled == 1,
        });
        sql.execute(
            "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload,answered,cancelled) VALUES (?1,'run-1','run-1','chat:Worker:thread-1',?2,?3,?4)",
            rusqlite::params![id, payload.to_string(), answered, cancelled],
        )
        .unwrap();
    }

    // Only the old pending one is asked to be asked again; the history is only counted.
    let counts = f.database.legacy_question_counts_for_run("run-1").unwrap();
    assert_eq!((counts.pending, counts.unreadable_history), (1, 2));
    let stuck = f.database.legacy_pending_questions().unwrap();
    assert_eq!(stuck.len(), 1);
    assert_eq!(stuck[0].thread_id.as_deref(), Some("thread-1"));
    assert_eq!(stuck[0].count, 1);

    // The new group still lists, counts and is answered; the old rows take no part.
    let pending = f.database.pending_user_questions().unwrap();
    let mut listed: Vec<_> = pending.iter().map(|q| q.id.as_str()).collect();
    listed.sort_unstable();
    assert_eq!(
        listed,
        group.iter().map(|q| q.id.as_str()).collect::<Vec<_>>()
    );
    assert!(
        f.database
            .user_question("question-old-pending-0")
            .unwrap()
            .is_none()
    );
    let gid = group[0].group_id.clone();
    assert!(matches!(
        f.storage.handle().answer_user_question_group(
            &gid,
            &answers(&group, &["a", "b", "c"]),
            &host(),
            &[]
        ),
        Ok(GroupAnswered::Saved(_))
    ));
}
