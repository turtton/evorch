//! The history tools never replay `plan_read` / `plan_update` input or output,
//! whoever asks, while every other record stays readable at its old position.
//!
//! Three layers share one project: the lead root, its direct child, and a lane
//! root with a child of its own. Each root's plan holds a canary that must stay
//! out of every thread tool's answer, including the roots' own.
use super::*;

const LEAD_PLAN: &str = "PLANCANARY-LEAD-7f3a";
const LANE_PLAN: &str = "PLANCANARY-LANE-91c2";
const ORPHAN: &str = "PLANCANARY-ORPHAN-5d10";
const CANARIES: [&str; 3] = [LEAD_PLAN, LANE_PLAN, ORPHAN];

fn call_use(id: &str, name: &str, input: Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn call_result(id: &str, body: &str, is_error: bool) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_call_id: id.into(),
        content: vec![ToolResultContent::Text { text: body.into() }],
        is_error,
    }
}

/// A root that planned, read the plan back, and then used an ordinary tool.
/// Ordinals: 0 user, 1 assistant (text, plan_update), 2 plan_update result,
/// 3 plan_read, 4 plan_read result, 5 shell, 6 shell result and an orphan result.
fn owner(label: &str, canary: &str) -> Vec<Message> {
    vec![
        user(vec![text(&format!("ORDINARYTEXT kickoff {label}"))]),
        assistant(vec![
            text(&format!("ORDINARYREPLY {label}")),
            call_use(
                "u1",
                "plan_update",
                json!({"expected_revision":0,"operations":[{"op":"add","client_ref":"a","title":canary}]}),
            ),
        ]),
        user(vec![call_result(
            "u1",
            &json!({"revision":1,"created":[["a","t1"]],"title":canary}).to_string(),
            false,
        )]),
        assistant(vec![call_use("r1", "plan_read", json!({"view":"tree"}))]),
        user(vec![call_result(
            "r1",
            &json!({"revision":1,"nodes":[{"id":"t1","title":canary}]}).to_string(),
            false,
        )]),
        assistant(vec![call_use(
            "s1",
            "shell",
            json!({"cmd":"echo OTHERTOOLINPUT"}),
        )]),
        user(vec![
            call_result("s1", &format!("OTHERTOOLRESULT {label}"), false),
            call_result("lost", &format!("{ORPHAN} {canary}"), false),
        ]),
    ]
}

struct Layers {
    f: Fixture,
}

impl Layers {
    fn new() -> Self {
        let f = Fixture::new();
        f.thread("lead", Some(f.project.path()), "run-100", |_| {});
        f.thread("lane", Some(f.project.path()), "run-200", |_| {});
        f.native_run("run-100", Some("lead"), None, owner("lead", LEAD_PLAN));
        f.native_run(
            "run-101",
            None,
            Some("run-100"),
            vec![
                user(vec![text("BRIEFTEXT shared by the lead")]),
                assistant(vec![call_use(
                    "u2",
                    "plan_update",
                    json!({"expected_revision":0,"operations":[{"op":"clear"}],"note":LEAD_PLAN}),
                )]),
                user(vec![call_result(
                    "u2",
                    &format!("denied: {LEAD_PLAN}"),
                    true,
                )]),
            ],
        );
        f.native_run("run-200", Some("lane"), None, owner("lane", LANE_PLAN));
        f.native_run(
            "run-201",
            None,
            Some("run-200"),
            vec![
                user(vec![text("BRIEFTEXT shared by the lane")]),
                assistant(vec![call_use("e1", "shell", json!({"cmd":"false"}))]),
                user(vec![call_result("e1", "shell failed", true)]),
            ],
        );
        f.store()
            .handle
            .append_run_ledger("run-100", "NOTETEXT lead working note")
            .unwrap();
        for run in ["run-100", "run-101", "run-200", "run-201"] {
            f.index(run);
        }
        Self { f }
    }

    fn who<'a>(&'a self, run: &'a str, thread: &'a str) -> Who<'a> {
        (run, Some(thread), Some(self.f.project.path()))
    }

    /// Everyone who can ask: both roots and one child under each.
    fn callers(&self) -> [Who<'_>; 4] {
        [
            self.who("run-100", "lead"),
            self.who("run-101", "lead"),
            self.who("run-200", "lane"),
            self.who("run-201", "lane"),
        ]
    }

    fn call(&self, who: Who<'_>, tool: &str, input: Value) -> Value {
        self.f.call(who, tool, input).unwrap()
    }
}

fn assert_clean(output: &Value, context: &str) {
    let text = output.to_string();
    for canary in CANARIES {
        assert!(!text.contains(canary), "{context}: {canary} in {text}");
    }
    assert!(!text.contains("plan_update"), "{context}: {text}");
    assert!(!text.contains("plan_read"), "{context}: {text}");
}

#[test]
fn no_caller_reads_any_plan_input_or_output_through_the_four_history_tools() {
    let l = Layers::new();
    for who in l.callers() {
        for thread in ["lead", "lane", "run-100", "run-101", "run-200", "run-201"] {
            let context = format!("{} reading {thread}", who.0);
            let reads = [
                json!({"thread": thread}),
                json!({"thread": thread, "view": "messages"}),
                json!({"thread": thread, "view": "messages", "max_bytes": 1024}),
            ];
            for input in reads {
                assert_clean(&l.call(who, "thread_read", input), &context);
            }
            let grep = l.call(
                who,
                "thread_grep",
                json!({"thread": thread, "pattern": "PLANCANARY|plan_(read|update)", "regex": true}),
            );
            assert_eq!(grep["total_hits"], 0, "{context}: {grep}");
            assert_clean(&grep, &context);
            let search = l.call(
                who,
                "thread_search",
                json!({"query": "PLANCANARY", "kinds": ["conversation", "tool_use", "tool_result"]}),
            );
            assert_eq!(count(&search), 0, "{context}: {search}");
            assert_clean(&search, &context);
        }
        let pages = l.f.drain(
            who,
            json!({"query": "PLANCANARY", "kinds": ["tool_use", "tool_result"]}),
            limits(1, 200),
        );
        for (page, _) in pages {
            assert_eq!(count(&page), 0, "{page}");
            assert_clean(&page, "paged search");
        }
    }
}

#[test]
fn a_ref_on_a_plan_block_and_its_neighbours_show_no_plan_content() {
    let l = Layers::new();
    let lane = l.who("run-201", "lane");
    // A guarded ref on the visible reply, moved onto the plan_update call
    // beside it, still resolves against the canonical snapshot.
    let found = l.call(lane, "thread_search", json!({"query": "ORDINARYREPLY"}));
    let reference = found["threads"][0]["snippets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|snippet| snippet["text"].as_str().unwrap().contains("lead"))
        .map(|snippet| snippet["ref"].as_str().unwrap().to_owned())
        .unwrap();
    assert!(reference.starts_with("run-100#1.0@"), "{reference}");
    let moved = reference.replacen("#1.0@", "#1.1@", 1);
    for around in [reference, moved, "run-100#1.1".into(), "run-100#6.1".into()] {
        let read = l.call(
            lane,
            "thread_read",
            json!({"thread": "lead", "view": "messages", "around": around, "before": 8, "after": 8}),
        );
        assert_clean(&read, &around);
        assert!(read.to_string().contains("ORDINARYREPLY lead"), "{around}");
    }
}

#[test]
fn other_records_keep_their_positions_and_stay_readable() {
    let l = Layers::new();
    let lane = l.who("run-201", "lane");
    let read = l.call(
        lane,
        "thread_read",
        json!({"thread": "lead", "view": "messages"}),
    );
    let shown = read.to_string();
    assert_eq!(read["message_count"], 7, "{shown}");
    for kept in [
        "ORDINARYTEXT kickoff lead",
        "ORDINARYREPLY lead",
        "OTHERTOOLINPUT",
        "OTHERTOOLRESULT lead",
        r#""ref":"run-100#1.0""#,
        r#""ref":"run-100#5.0""#,
        r#""ref":"run-100#6.0""#,
    ] {
        assert!(shown.contains(kept), "{kept}: {shown}");
    }
    // Plan blocks leave their slots empty instead of shifting the others.
    for gone in [r#""ref":"run-100#1.1""#, r#""ref":"run-100#6.1""#] {
        assert!(!shown.contains(gone), "{gone}: {shown}");
    }
    let grep = l.call(
        lane,
        "thread_grep",
        json!({"thread": "lead", "pattern": "OTHERTOOLRESULT"}),
    );
    assert_eq!(grep["hits"][0]["ref"], "run-100#6.0");
    assert_eq!(grep["hits"][0]["tool_name"], "shell");
}

#[test]
fn conversation_working_notes_briefs_and_other_tools_stay_visible_to_everyone() {
    let l = Layers::new();
    for who in l.callers() {
        for (tool, input, wanted) in [
            (
                "thread_grep",
                json!({"thread": "lead", "pattern": "BRIEFTEXT|OTHERTOOLRESULT|ORDINARYREPLY", "regex": true, "runs": ["run-100", "run-101"]}),
                3,
            ),
            (
                "thread_grep",
                json!({"thread": "lane", "pattern": "BRIEFTEXT|OTHERTOOLRESULT|ORDINARYREPLY", "regex": true}),
                3,
            ),
        ] {
            let grep = l.call(who, tool, input);
            assert_eq!(
                grep["total_hits"].as_u64().unwrap(),
                wanted,
                "{}: {grep}",
                who.0
            );
        }
        let search = l.call(
            who,
            "thread_search",
            json!({"query": "OTHERTOOLRESULT", "kinds": ["tool_result"]}),
        );
        assert_eq!(count(&search), 2, "{}: {search}", who.0);
        let note = l.call(
            who,
            "thread_search",
            json!({"query": "NOTETEXT", "kinds": ["working_note"]}),
        );
        assert_eq!(count(&note), 1, "{}: {note}", who.0);
        let overview = l.call(who, "thread_read", json!({"thread": "lane"}));
        assert_eq!(
            overview["child_runs"]["latest"][0]["last_tool_error"],
            json!({"tool_name": "shell", "class": "error"}),
            "{overview}"
        );
        let lead = l.call(who, "thread_read", json!({"thread": "lead"}));
        assert!(
            lead.to_string().contains("NOTETEXT lead working note"),
            "{lead}"
        );
        assert_eq!(
            lead["child_runs"]["latest"][0]["last_tool_error"],
            Value::Null,
            "a plan_update failure is not reported: {lead}"
        );
    }
}

#[test]
fn a_result_whose_tool_cannot_be_named_is_hidden_like_plan_output() {
    let l = Layers::new();
    // The same call ID used for two different tools names neither result.
    l.f.native_run(
        "run-300",
        Some("mixed"),
        None,
        vec![
            assistant(vec![
                call_use("x", "shell", json!({})),
                call_use("x", "plan_read", json!({})),
            ]),
            user(vec![call_result("x", "AMBIGUOUS-RESULT-BODY", false)]),
            assistant(vec![text("ORDINARYREPLY mixed")]),
        ],
    );
    l.f.thread("mixed", Some(l.f.project.path()), "run-300", |_| {});
    l.f.index("run-300");
    let who = l.who("run-100", "lead");
    let grep = l.call(
        who,
        "thread_grep",
        json!({"thread": "mixed", "pattern": "AMBIGUOUS"}),
    );
    assert_eq!(grep["total_hits"], 0, "{grep}");
    let search = l.call(
        who,
        "thread_search",
        json!({"query": "AMBIGUOUS-RESULT-BODY", "kinds": ["tool_result"]}),
    );
    assert_eq!(count(&search), 0, "{search}");
    let read = l.call(
        who,
        "thread_read",
        json!({"thread": "mixed", "view": "messages"}),
    );
    assert!(!read.to_string().contains("AMBIGUOUS"), "{read}");
    assert!(read.to_string().contains("ORDINARYREPLY mixed"), "{read}");
}

#[test]
fn hidden_plan_blocks_are_paid_for_by_the_scan_budget_and_no_public_hit_is_lost() {
    let f = Fixture::new();
    let own = f.own();
    // 200 consecutive hidden blocks sit before each public hit, far beyond one page.
    let mut messages = Vec::new();
    for round in 0..3 {
        let ids: Vec<String> = (0..100).map(|i| format!("p{round}-{i}")).collect();
        messages.push(assistant(
            ids.iter()
                .map(|id| call_use(id, "plan_update", json!({"title": id})))
                .collect(),
        ));
        messages.push(user(
            ids.iter().map(|id| call_result(id, "ok", false)).collect(),
        ));
        messages.push(assistant(vec![text(&format!("PUBLICNEEDLE {round}"))]));
    }
    f.native_run("run-100", Some("own"), None, messages);
    f.index("run-100");
    let max_block = f.max_block_bytes();
    let args =
        json!({"query": "PUBLICNEEDLE", "kinds": ["conversation", "tool_use", "tool_result"]});
    for sweep in [limits(7, 1024), limits(64, 4096)] {
        let pages = f.drain(own, args.clone(), sweep);
        assert!(pages.len() > 3, "{sweep:?}");
        for (page, stats) in &pages {
            assert_scan_bounds(*stats, sweep, max_block, 2);
            assert_clean(page, "hidden run");
        }
        let (counts, refs) = collected(&pages);
        assert_eq!(counts, BTreeMap::from([("own".to_owned(), 3)]), "{sweep:?}");
        let expected: Vec<_> = ["run-100#2.0", "run-100#5.0", "run-100#8.0"]
            .map(|reference| ("own".to_owned(), reference.to_owned()))
            .into();
        assert_eq!(refs, expected, "{sweep:?}");
    }
}

const LINK_ID: &str = "PLANLINKCANARY-t9";

fn delegate_call(id: &str, input: Value) -> ContentBlock {
    call_use(id, "delegate", input)
}

fn refusal() -> String {
    format!(
        "{} cannot be used: PLANLINKREFUSAL",
        crate::conversation_plan::link::PLAN_LINK_REFUSAL
    )
}

/// A root that delegated five times; every call's prompt is public. Calls 0 and 1 differ only in
/// the plan leaf the first one names; call 2 was refused for its leaf; call 3's name fills the
/// 4096 bytes the index keeps of a call, so its prompt is beyond the index; call 4 writes the
/// field's name into its prompt and into another object.
fn delegator() -> Vec<Message> {
    let long_name = format!("LONGNAME-PUBLIC {}", "n".repeat(5000));
    let target = json!({"role": "explorer"});
    vec![
        user(vec![text("ORDINARYTEXT kickoff delegator")]),
        assistant(vec![
            delegate_call(
                "d0",
                json!({"target": target, "prompt": "SAMEPROMPT shared", "plan_task_id": LINK_ID}),
            ),
            delegate_call(
                "d1",
                json!({"target": target, "prompt": "SAMEPROMPT shared"}),
            ),
            delegate_call(
                "d2",
                json!({"target": target, "prompt": "REFUSEDPROMPT shared", "plan_task_id": LINK_ID}),
            ),
            delegate_call(
                "d4",
                json!({
                    "target": {"role": "explorer", "plan_task_id": "NESTED-KEEP"},
                    "prompt": "explain the plan_task_id field",
                    "plan_task_id": LINK_ID,
                }),
            ),
        ]),
        user(vec![
            call_result("d0", "OKRESULT-0", false),
            call_result("d1", "OKRESULT-1", false),
            call_result("d2", &refusal(), true),
            call_result("d4", "OKRESULT-4", false),
        ]),
        assistant(vec![delegate_call(
            "d3",
            json!({"target": target, "name": long_name, "prompt": "LONGPROMPT tail", "plan_task_id": LINK_ID}),
        )]),
        user(vec![call_result("d3", "OKRESULT-3", false)]),
    ]
}

struct Delegations {
    f: Fixture,
}

impl Delegations {
    fn new() -> Self {
        let f = Fixture::new();
        f.thread("lead", Some(f.project.path()), "run-400", |_| {});
        f.native_run("run-400", Some("lead"), None, delegator());
        f.native_run(
            "run-401",
            None,
            Some("run-400"),
            vec![user(vec![text("BRIEFTEXT child")])],
        );
        f.index("run-400");
        f.index("run-401");
        Self { f }
    }

    fn child(&self) -> Who<'_> {
        ("run-401", Some("lead"), Some(self.f.project.path()))
    }

    fn call(&self, tool: &str, input: Value) -> Value {
        self.f.call(self.child(), tool, input).unwrap()
    }

    fn search(&self, query: &str) -> Value {
        self.call(
            "thread_search",
            json!({"query": query, "kinds": ["tool_use", "tool_result"]}),
        )
    }

    fn snippets(&self, query: &str) -> Vec<(String, String)> {
        self.search(query)["threads"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|thread| thread["snippets"].as_array().unwrap())
            .map(|snippet| {
                (
                    snippet["ref"].as_str().unwrap().to_owned(),
                    snippet["text"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }
}

#[test]
fn a_leaf_named_by_a_delegate_is_dropped_from_the_call_and_its_prompt_and_refs_stay() {
    let d = Delegations::new();
    // The two calls differ only in the leaf: both are found by their prompt, with equal snippets.
    let same = d.snippets("SAMEPROMPT");
    assert_eq!(same.len(), 2, "{same:?}");
    assert_eq!(same[0].1, same[1].1);
    let refs: Vec<_> = same
        .iter()
        .map(|(reference, _)| reference.as_str())
        .collect();
    assert!(refs[0].starts_with("run-400#1.0@") && refs[1].starts_with("run-400#1.1@"));
    assert_eq!(count(&d.search("SAMEPROMPT")), 2);
    for query in [LINK_ID, "PLANLINKCANARY", "PLANLINKREFUSAL"] {
        assert_eq!(count(&d.search(query)), 0, "{query}");
    }
    // A prompt or another object that names the field is the caller's own text.
    assert_eq!(count(&d.search("NESTED-KEEP")), 1);
    assert_eq!(count(&d.search("plan_task_id")), 1);

    // Guarded and plain refs read the original blocks, in place.
    for around in [same[0].0.clone(), "run-400#1.0".to_owned()] {
        let read = d
            .call(
                "thread_read",
                json!({"thread":"lead","view":"messages","around":around,"before":0,"after":0}),
            )
            .to_string();
        assert!(read.contains("SAMEPROMPT shared"), "{around}: {read}");
        assert!(read.contains(r#""ref":"run-400#1.0""#), "{around}: {read}");
        assert!(!read.contains(LINK_ID), "{around}: {read}");
    }

    // Every record keeps its position; the refusal alone is left out.
    let read = d
        .call("thread_read", json!({"thread":"lead","view":"messages"}))
        .to_string();
    for text in [LINK_ID, "PLANLINKREFUSAL"] {
        assert!(!read.contains(text), "{text}: {read}");
    }
    for kept in [
        "SAMEPROMPT shared",
        "REFUSEDPROMPT shared",
        "LONGNAME-PUBLIC",
        r#""ref":"run-400#1.0""#,
        r#""ref":"run-400#1.2""#,
    ] {
        assert!(read.contains(kept), "{kept}: {read}");
    }
    // The refusal is the one result left out; the successful results around it stay.
    let refused = d
        .call(
            "thread_read",
            json!({"thread":"lead","view":"messages","around":"run-400#2.2","before":0,"after":0}),
        )
        .to_string();
    assert!(!refused.contains("PLANLINKREFUSAL"), "{refused}");
    assert!(!refused.contains(r#""ref":"run-400#2.2""#), "{refused}");
    for (at, kept) in [
        ("1.3", "explain the plan_task_id field"),
        ("1.3", "NESTED-KEEP"),
        ("2.0", "OKRESULT-0"),
        ("2.1", "OKRESULT-1"),
        ("4.0", "OKRESULT-3"),
        ("2.3", "OKRESULT-4"),
    ] {
        let read = d
            .call(
                "thread_read",
                json!({"thread":"lead","view":"messages","around":format!("run-400#{at}"),"before":0,"after":0}),
            )
            .to_string();
        assert!(read.contains(kept), "{at} {kept}: {read}");
        assert!(
            read.contains(&format!(r#""ref":"run-400#{at}""#)),
            "{at}: {read}"
        );
        assert!(!read.contains(LINK_ID), "{at}: {read}");
    }
}

#[test]
fn a_prompt_beyond_the_indexed_part_of_a_call_is_found_by_its_name_and_read_in_full() {
    let d = Delegations::new();
    let found = d.snippets("LONGNAME-PUBLIC");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].0.starts_with("run-400#3.0@"), "{found:?}");
    assert!(!found[0].1.contains(LINK_ID), "{found:?}");
    // The index does not hold the prompt; the canonical read does.
    assert_eq!(count(&d.search("LONGPROMPT")), 0);
    let around = d
        .call(
            "thread_read",
            json!({"thread":"lead","view":"messages","around":found[0].0,"before":0,"after":0}),
        )
        .to_string();
    assert!(around.contains("LONGPROMPT tail"), "{around}");
    assert!(!around.contains(LINK_ID), "{around}");
    let grep = d.call(
        "thread_grep",
        json!({"thread":"lead","pattern":"LONGPROMPT"}),
    );
    assert_eq!(grep["total_hits"], 1, "{grep}");
    assert_eq!(grep["hits"][0]["ref"], "run-400#3.0");
    for pattern in [LINK_ID, "PLANLINKREFUSAL"] {
        let grep = d.call("thread_grep", json!({"thread":"lead","pattern":pattern}));
        assert_eq!(grep["total_hits"], 0, "{pattern}: {grep}");
    }
    let named = d.call(
        "thread_grep",
        json!({"thread":"lead","pattern":"NESTED-KEEP|plan_task_id","regex":true}),
    );
    assert_eq!(named["total_hits"], 1, "{named}");
}

#[test]
fn an_index_row_of_the_previous_extractor_holding_a_plan_leaf_adds_nothing_until_it_is_extracted_again()
 {
    let d = Delegations::new();
    let previous = storage::thread_index::EXTRACTOR_VERSION - 1;
    let conn = rusqlite::Connection::open(&d.f.store().db_path).unwrap();
    // What the previous extractor left behind: the leaf is in the indexed call.
    conn.execute(
        "UPDATE conversation_blocks SET text = REPLACE(text, '\"prompt\"', ?1) \
         WHERE run_id = 'run-400' AND kind = 'tool_use'",
        [format!("\"plan_task_id\":\"{LINK_ID}\",\"prompt\"")],
    )
    .unwrap();
    conn.execute(
        "UPDATE thread_index_runs SET extractor_version = ?1, indexed_extractor_version = ?1 \
         WHERE run_id = 'run-400'",
        [previous],
    )
    .unwrap();
    for query in [LINK_ID, "SAMEPROMPT", "NESTED-KEEP"] {
        let result = d.search(query);
        assert_eq!(count(&result), 0, "{query}: {result}");
        assert!(!result.to_string().contains(LINK_ID), "{query}: {result}");
        assert_eq!(result["index"]["pending"], 1, "{result}");
    }
    let grep = d.call("thread_grep", json!({"thread":"lead","pattern":LINK_ID}));
    assert_eq!(grep["total_hits"], 0, "{grep}");

    // Extracted again at the same source position: the public prompt is found, the leaf is not.
    conn.execute(
        "UPDATE thread_index_runs SET extractor_version = ?1 WHERE run_id = 'run-400'",
        [storage::thread_index::EXTRACTOR_VERSION],
    )
    .unwrap();
    d.f.index("run-400");
    let found = d.snippets("SAMEPROMPT");
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].0.starts_with("run-400#1.0@"), "{found:?}");
    assert_eq!(count(&d.search(LINK_ID)), 0);
}

fn lane_brief_input(objective: &str, extra: Value) -> Value {
    let mut input = json!({"brief": {
        "objective": objective,
        "inputs": [],
        "deliverables": ["artifact"],
        "acceptance_criteria": ["reviewed"],
        "constraints": [],
        "report_policy": "attached",
    }});
    for (key, value) in extra.as_object().unwrap() {
        input[key] = value.clone();
    }
    input
}

#[test]
fn a_leaf_named_by_a_lane_open_is_dropped_but_its_brief_and_neighbouring_results_stay() {
    let f = Fixture::new();
    f.thread("lead", Some(f.project.path()), "run-500", |_| {});
    f.native_run(
        "run-500",
        Some("lead"),
        None,
        vec![
            user(vec![text("ORDINARYTEXT kickoff lanes")]),
            assistant(vec![
                call_use(
                    "l0",
                    "lane_open",
                    lane_brief_input("LANEOBJECTIVE shared", json!({"plan_task_id": LINK_ID})),
                ),
                call_use(
                    "l1",
                    "lane_open",
                    lane_brief_input("LANEOBJECTIVE shared", json!({})),
                ),
                call_use(
                    "l2",
                    "lane_open",
                    lane_brief_input("LANEREFUSED", json!({"plan_task_id": LINK_ID})),
                ),
            ]),
            user(vec![
                call_result("l0", "LANEOK-0", false),
                call_result("l1", "LANEOK-1", false),
                call_result("l2", &refusal(), true),
            ]),
        ],
    );
    f.native_run(
        "run-501",
        None,
        Some("run-500"),
        vec![user(vec![text("BRIEFTEXT child")])],
    );
    f.index("run-500");
    f.index("run-501");
    let who: Who<'_> = ("run-501", Some("lead"), Some(f.project.path()));
    let search = |query: &str| {
        f.call(
            who,
            "thread_search",
            json!({"query": query, "kinds": ["tool_use", "tool_result"]}),
        )
        .unwrap()
    };
    assert_eq!(count(&search("LANEOBJECTIVE")), 2);
    assert_eq!(count(&search("LANEREFUSED")), 1);
    for query in [LINK_ID, "PLANLINKREFUSAL"] {
        assert_eq!(count(&search(query)), 0, "{query}");
    }
    let read = f
        .call(
            who,
            "thread_read",
            json!({"thread":"lead","view":"messages"}),
        )
        .unwrap()
        .to_string();
    for text in [LINK_ID, "PLANLINKREFUSAL"] {
        assert!(!read.contains(text), "{text}: {read}");
    }
    for kept in [
        "LANEOBJECTIVE shared",
        "LANEREFUSED",
        "LANEOK-0",
        "LANEOK-1",
    ] {
        assert!(read.contains(kept), "{kept}: {read}");
    }
}

const REF_TASK: &str = "PLANREFCANARY-t4";

fn ask_call(id: &str, title: &str, refs: Value) -> ContentBlock {
    call_use(
        id,
        "ask_user",
        json!({"title": title, "questions": [{"heading": "Scope", "body": "ASKBODY which?"}], "refs": refs}),
    )
}

/// The calls of X1: a valid plan ref beside an artifact, a plan ref with an extra field, a
/// numeric task ID, a task the plan lacks, `refs` that is not an array, and an artifact element
/// carrying a task ID. The refusals are the ones `ask_user` answers with.
fn asker() -> Vec<Message> {
    let task = json!({"kind": "plan_task", "task_id": REF_TASK});
    let artifact = json!({"kind": "artifact", "id": "artifact-VISIBLEREF"});
    let shape = "invalid arguments: ask_user input does not match the schema at refs[0]";
    let plan = format!(
        "{} 1 cannot be used: it does not name a task of this conversation's plan PLANREFREFUSAL",
        crate::meta::ASK_PLAN_REF_REFUSAL
    );
    vec![
        user(vec![text("ORDINARYTEXT kickoff asker")]),
        assistant(vec![
            ask_call("a0", "TITLE-0", json!([task, artifact])),
            ask_call(
                "a1",
                "TITLE-1",
                json!([{"kind": "plan_task", "task_id": REF_TASK, "extra": 1}]),
            ),
            ask_call(
                "a2",
                "TITLE-2",
                json!([{"kind": "plan_task", "task_id": 80_417_263}]),
            ),
            ask_call("a3", "TITLE-3", json!([task])),
            ask_call("a4", "TITLE-4", task.clone()),
            ask_call(
                "a5",
                "TITLE-5",
                json!([{"kind": "artifact", "task_id": REF_TASK}, artifact]),
            ),
        ]),
        user(vec![
            call_result("a0", "ASKOK-0", false),
            call_result("a1", shape, true),
            call_result("a2", shape, true),
            call_result("a3", &plan, true),
            call_result("a4", shape, true),
            call_result("a5", shape, true),
        ]),
    ]
}

#[test]
fn a_task_named_by_an_ask_user_ref_is_in_none_of_the_thread_tools() {
    let f = Fixture::new();
    f.thread("lead", Some(f.project.path()), "run-600", |_| {});
    f.native_run("run-600", Some("lead"), None, asker());
    f.native_run(
        "run-601",
        None,
        Some("run-600"),
        vec![user(vec![text("BRIEFTEXT child")])],
    );
    f.index("run-600");
    f.index("run-601");
    let who: Who<'_> = ("run-601", Some("lead"), Some(f.project.path()));
    let call = |tool: &str, input: Value| f.call(who, tool, input).unwrap();
    let search = |query: &str| {
        call(
            "thread_search",
            json!({"query": query, "kinds": ["tool_use", "tool_result"]}),
        )
    };
    let hidden = [REF_TASK, "PLANREFCANARY", "80417263", "PLANREFREFUSAL"];
    for query in hidden {
        assert_eq!(count(&search(query)), 0, "{query}");
        let grep = call("thread_grep", json!({"thread": "lead", "pattern": query}));
        assert_eq!(grep["total_hits"], 0, "{query}: {grep}");
    }
    // Every call stays a block of its own, with its questions and its other refs.
    assert_eq!(count(&search("ASKBODY")), 6);
    assert_eq!(count(&search("VISIBLEREF")), 2);
    let read = call("thread_read", json!({"thread": "lead", "view": "messages"})).to_string();
    let mut reads = vec![read.clone()];
    for at in 0..6 {
        reads.push(
            call(
                "thread_read",
                json!({"thread":"lead","view":"messages","around":format!("run-600#1.{at}"),"before":1,"after":8}),
            )
            .to_string(),
        );
    }
    for shown in &reads {
        for value in hidden {
            assert!(!shown.contains(value), "{value}: {shown}");
        }
    }
    for kept in [
        "TITLE-0",
        "TITLE-5",
        "VISIBLEREF",
        "ASKOK-0",
        "schema at refs[0]",
    ] {
        assert!(read.contains(kept), "{kept}: {read}");
    }
    let snippets: Vec<String> = search("TITLE-3")["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|thread| thread["snippets"].to_string())
        .collect();
    assert!(!snippets.concat().contains(REF_TASK), "{snippets:?}");
    // The saved messages are what they were.
    let saved = f
        .store()
        .restore_record("run-600".parse().unwrap())
        .unwrap();
    assert!(saved.unwrap().messages_json.contains(REF_TASK));
}
