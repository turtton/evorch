//! What the plan reminder reads of a plan and of the runs and lanes that follow its leaves, and
//! when a root's own requests carry it. Real storage and real child runs; the scripted model
//! holds each run at a gate the test opens, so every state is reached by an explicit step.
use super::link::{THREAD, World, delegate, done, plan_add};
use super::*;
use crate::conversation_plan::reminder::{self, EMPTY_PLAN_REMINDER, STALLED_PLAN_REMINDER};
use crate::escalation_review::support::SingleQuestion as _;
use crate::escalation_review::support::tool_response;
use event_bus::{EventKind, PlanTaskStatus};
use storage::conversation_plan::{PLAN_MAX_BYTES, PLAN_MAX_NODES, PlanLeafFollow, PlanOpenLeaf};

fn caller<'a>(run: RunId, mailbox: &'a Arc<crate::mailbox::RunMailbox>) -> Caller<'a> {
    Caller { run, mailbox }
}

/// `count` reads of the plan; each differs, so the identical-call guard never applies.
fn plan_reads(first: u32, count: u32) -> Vec<providers::ChatResponse> {
    (first..first + count)
        .map(|limit| {
            tool_response(
                &format!("read-{limit}"),
                "plan_read",
                json!({"view":"tree","limit":limit}),
            )
        })
        .collect()
}

/// How many reminders the last request holds; each later request repeats the earlier ones.
fn reminders_seen(requests: &[Vec<Message>]) -> usize {
    requests
        .last()
        .into_iter()
        .flatten()
        .filter(|message| {
            message.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text }
                    if text == STALLED_PLAN_REMINDER || text == EMPTY_PLAN_REMINDER)
            })
        })
        .count()
}

/// A root that stays alive at its model gate with one background child at its own gate.
struct Held {
    w: World,
    root: RunId,
    root_gate: Arc<Notify>,
    child: RunId,
    child_gate: Arc<Notify>,
    /// Requests the root has sent when `held` returns.
    requests_sent: usize,
}

/// The root sends its first request (`before_delegate` responses first), adds a leaf for a
/// background child, delegates it to that leaf, and is held at its next request; the child is held
/// at its first.
async fn held(
    before_delegate: Vec<providers::ChatResponse>,
    then: Vec<providers::ChatResponse>,
) -> Held {
    let mut w = World::new();
    let root_gate = w.gate("ROOT").await;
    let child_gate = w.gate("CHILD-R").await;
    let before = before_delegate.len() as u32;
    let mut script = before_delegate;
    script.push(plan_add(
        "pd",
        u64::from(before),
        json!([{"op":"add","client_ref":"w","title":"worker"}]),
    ));
    script.push(delegate(
        "d1",
        "CHILD-R work",
        json!({"background":true,"plan_task_id":World::task_id(before + 1)}),
    ));
    let manual = before + 1;
    script.extend(then);
    w.script("ROOT", script).await;
    w.model
        .add_keyed(
            "CHILD-R",
            [
                Err(RuntimeError::Model {
                    reason: "child failure".into(),
                }),
                Err(RuntimeError::Model {
                    reason: "child failure".into(),
                }),
            ],
        )
        .await;
    let root = w.start_root();
    for step in 0..=manual {
        root_gate.notify_one();
        if step < manual {
            w.leaf_is(&World::task_id(step + 1), PlanTaskStatus::Pending)
                .await;
        }
    }
    let child = RunId::new(2);
    w.leaf_is(&World::task_id(manual), PlanTaskStatus::InProgress)
        .await;
    Held {
        w,
        root,
        root_gate,
        child,
        child_gate,
        requests_sent: manual as usize + 2,
    }
}

impl Held {
    /// Lets the root answer one request at a time until it has sent `total` requests; it is held
    /// at the last one. A permit is given only after the request it answers was observed.
    async fn drive(&self, total: usize) {
        let mut sent = self.requests_sent;
        while sent < total {
            self.root_gate.notify_one();
            sent += 1;
            wait_root_requests(&self.w, sent).await;
        }
    }

    fn look(&self, detail: bool) -> Result<reminder::Look, String> {
        let mailbox = self.w.runtime.run_mailbox(self.root).unwrap();
        self.w
            .runtime
            .look_at_plan(&caller(self.root, &mailbox), detail)
    }

    async fn end(self) {
        let _ = self.w.runtime.cancel(self.root);
        let _ = self.w.runtime.cancel(self.child);
        self.root_gate.notify_waiters();
        self.child_gate.notify_waiters();
        let _ = self.w.runtime.wait(self.root).await;
    }
}

#[tokio::test]
async fn only_the_roots_own_execution_may_look_at_its_plan() {
    let h = held(vec![], vec![done()]).await;
    let mailbox = h.w.runtime.run_mailbox(h.root).unwrap();
    let child_mailbox = h.w.runtime.run_mailbox(h.child).unwrap();
    let own =
        h.w.runtime
            .look_at_plan(&caller(h.root, &mailbox), false)
            .unwrap();
    assert!(!own.empty && own.own_business.is_none());
    assert_eq!(
        own.mark.identity,
        storage::conversation_plan::plan_id_for_thread(THREAD)
    );
    // A child has no plan, whatever it names; neither does an old mailbox of the same RunId.
    for (run, mailbox) in [(h.child, &child_mailbox), (h.root, &child_mailbox)] {
        let refused =
            h.w.runtime
                .look_at_plan(&caller(run, mailbox), true)
                .err()
                .expect("refused");
        assert!(refused.starts_with("binding_conflict"), "{refused}");
    }
    h.end().await;
}

#[tokio::test]
async fn an_unplanned_conversation_reads_as_empty_under_a_name_of_its_own() {
    let w = World::new();
    let gate = w.gate("ROOT").await;
    w.script("ROOT", vec![done()]).await;
    let root = w.start_root();
    let mailbox = w.runtime.run_mailbox(root).unwrap();
    let look = w
        .runtime
        .look_at_plan(&caller(root, &mailbox), true)
        .unwrap();
    assert!(look.empty && look.mark.revision == 0);
    assert!(look.mark.identity.starts_with("thread:"));
    assert_ne!(
        look.mark.identity,
        storage::conversation_plan::plan_id_for_thread(THREAD)
    );
    assert_eq!(
        look.own_business,
        Some(false),
        "no leaf, nothing to remind of"
    );
    gate.notify_one();
    let _ = w.runtime.wait(root).await;
}

#[tokio::test]
async fn a_leaf_is_the_roots_business_when_it_is_its_own_or_its_source_ended() {
    // A running child's leaf is not.
    let h = held(vec![], vec![done()]).await;
    assert_eq!(h.look(true).unwrap().own_business, Some(false));
    h.end().await;

    // A failed, cancelled or stopped child's leaf is.
    for how in ["failed", "cancelled", "stopped"] {
        let h = held(vec![], vec![done()]).await;
        match how {
            "failed" => h.child_gate.notify_one(),
            "cancelled" => h.w.runtime.cancel(h.child).unwrap(),
            _ => {
                h.w.runtime
                    .stop(h.child, crate::StopScope::SelfOnly)
                    .unwrap()
            }
        }
        let _ = h.w.runtime.wait(h.child).await;
        let mut h = h;
        let ended = if how == "failed" {
            PlanTaskStatus::Blocked
        } else {
            PlanTaskStatus::Interrupted
        };
        h.w.leaf_is(&World::task_id(1), ended).await;
        assert_eq!(h.look(true).unwrap().own_business, Some(true), "{how}");
        h.end().await;
    }
}

#[tokio::test]
async fn a_child_waiting_for_an_answer_is_blocked_in_the_plan_but_not_ended() {
    let mut h = held(vec![], vec![done()]).await;
    let question =
        h.w.runtime
            .request_user_question(h.child, "needs an answer".into(), vec![], true)
            .unwrap();
    h.w.leaf_is(&World::task_id(1), PlanTaskStatus::Blocked)
        .await;
    assert_eq!(h.look(true).unwrap().own_business, Some(false));
    h.w.runtime
        .answer_user_question(&question.id, "ok")
        .unwrap();
    h.end().await;
}

#[tokio::test]
async fn a_manual_leaf_beside_a_running_child_is_the_roots_business_and_a_finished_one_is_not() {
    let h = held(
        vec![plan_add(
            "p1",
            0,
            json!([{"op":"add","client_ref":"m","title":"Manual task"}]),
        )],
        vec![done()],
    )
    .await;
    assert_eq!(h.look(true).unwrap().own_business, Some(true));
    // The manual leaf completed by the model: only the running child's leaf is left open.
    let rev = h.w.revision();
    let mailbox = h.w.runtime.run_mailbox(h.root).unwrap();
    h.w.runtime
        .apply_plan(
            &caller(h.root, &mailbox),
            rev,
            vec![storage::conversation_plan::PlanOperation::Update {
                task: storage::conversation_plan::TaskRef::Id(World::task_id(1)),
                title: None,
                description: None,
                result: None,
                blocker: None,
                weight: None,
                status: Some(PlanTaskStatus::Completed),
            }],
        )
        .unwrap();
    assert_eq!(h.look(true).unwrap().own_business, Some(false));
    h.end().await;
}

#[tokio::test]
async fn what_follows_a_leaf_decides_without_any_leaf_text() {
    let w = World::new();
    let read = |follow: PlanLeafFollow, plan_bytes: usize, node_count: u32| {
        w.runtime.judge(
            THREAD,
            &storage::conversation_plan::PlanReminderRead {
                plan_id: Some("plan-x".into()),
                revision: 3,
                node_count,
                plan_bytes: plan_bytes as u64,
                open_leaves: Some(vec![PlanOpenLeaf {
                    task_id: "plan-x:1".into(),
                    follow,
                }]),
            },
        )
    };
    let table = [
        (PlanLeafFollow::Manual, true),
        (PlanLeafFollow::Lane { terminal: true }, true),
        (PlanLeafFollow::Lane { terminal: false }, false),
        // A run the runtime cannot observe, and a source that is no run at all, prove nothing.
        (
            PlanLeafFollow::Delegate {
                source_id: RunId::new(404).to_string(),
            },
            false,
        ),
        (
            PlanLeafFollow::Delegate {
                source_id: "not-a-run".into(),
            },
            false,
        ),
    ];
    for (follow, business) in table {
        let look = read(follow.clone(), 10, 3);
        assert_eq!(look.own_business, Some(business), "{follow:?}");
        assert!(!look.full && !look.empty);
    }
    assert!(read(PlanLeafFollow::Manual, PLAN_MAX_BYTES, 3).full);
    assert!(read(PlanLeafFollow::Manual, 10, PLAN_MAX_NODES as u32).full);
    assert!(
        !read(
            PlanLeafFollow::Manual,
            PLAN_MAX_BYTES - 1,
            PLAN_MAX_NODES as u32 - 1
        )
        .full
    );
}

/// Waits until the root has sent `count` requests; the gate holds it at the last one.
async fn wait_root_requests(w: &World, count: usize) {
    loop {
        let all = w.model.observed().await.len();
        if w.requests_of("ROOT").await.len() >= count {
            return;
        }
        w.model.wait_for_request(all).await;
    }
}

#[tokio::test]
async fn a_root_with_only_a_running_child_is_never_reminded_however_long_it_works() {
    let reads = plan_reads(1, 40);
    let total = 2 + reads.len() + 1;
    let h = held(vec![], [reads, vec![done()]].concat()).await;
    h.drive(total).await;
    assert_eq!(reminders_seen(&h.w.requests_of("ROOT").await), 0);
    h.end().await;
}

#[tokio::test]
async fn a_root_with_a_manual_leaf_is_reminded_once_and_the_child_never() {
    let reads = plan_reads(1, 45);
    let total = 3 + reads.len() + 1;
    let h = held(
        vec![plan_add(
            "p1",
            0,
            json!([{"op":"add","client_ref":"m","title":"Manual task"}]),
        )],
        [reads, vec![done()]].concat(),
    )
    .await;
    h.drive(total).await;
    assert_eq!(reminders_seen(&h.w.requests_of("ROOT").await), 1);
    assert_eq!(reminders_seen(&h.w.requests_of("CHILD-R").await), 0);
    h.end().await;
}

#[tokio::test]
async fn a_root_whose_child_failed_is_reminded_once_after_the_leaf_stopped_changing() {
    let reads = plan_reads(1, 30);
    let total = 2 + reads.len() + 1;
    let mut h = held(vec![], [reads, vec![done()]].concat()).await;
    h.child_gate.notify_one();
    let _ = h.w.runtime.wait(h.child).await;
    h.w.leaf_is(&World::task_id(1), PlanTaskStatus::Blocked)
        .await;
    h.drive(total).await;
    assert_eq!(reminders_seen(&h.w.requests_of("ROOT").await), 1);
    h.end().await;
}

/// A `delegate` that names no leaf leaves the plan empty, so starts through the tools can
/// raise the empty-plan reminder too (the cache e2e covers that end to end). This case starts
/// children by an internal API that binds no leaf, and hands what they produce to the state the
/// same way `spawn_delegate` and `publish_budget` do: the root records the start it issued, the
/// runtime's own registration (`lanes.started`, written when a child is registered) reports it.
#[tokio::test]
async fn two_registered_starts_while_the_plan_is_empty_are_counted_from_the_runtimes_registration()
{
    let w = World::new();
    let gate = w.gate("ROOT").await;
    w.script("ROOT", vec![done()]).await;
    let child_gate = w.gate("CHILD-S").await;
    let root = w.start_root();
    let mailbox = w.runtime.run_mailbox(root).unwrap();
    let mut state = reminder::PlanReminderState::default();
    let look = w
        .runtime
        .look_at_plan(&caller(root, &mailbox), false)
        .unwrap();
    assert!(look.empty);
    state.observe(&look.mark, look.empty);

    let drain = |w: &World| -> Vec<String> {
        w.runtime
            .shared
            .lanes
            .started
            .lock()
            .unwrap()
            .remove(&root)
            .unwrap_or_default()
    };
    let start_child = |w: &World, name: &str| {
        let child = w
            .runtime
            .delegate_background_as_child_with(
                root,
                Role::Worker,
                format!("CHILD-S {name}"),
                RunConfig::default(),
                |_| Ok(()),
            )
            .unwrap();
        child.to_string()
    };

    // One start: not enough, whether or not it was registered.
    let first = start_child(&w, "one");
    state.start_issued(first.clone());
    state.starts_registered(drain(&w));
    let look = w
        .runtime
        .look_at_plan(&caller(root, &mailbox), false)
        .unwrap();
    state.observe(&look.mark, look.empty);
    assert!(!state.empty_due(&look.mark));
    assert_eq!(w.revision(), 0, "no leaf was made for it");

    // A second, different one: due, once.
    let second = start_child(&w, "two");
    state.start_issued(second.clone());
    state.starts_registered(drain(&w));
    let look = w
        .runtime
        .look_at_plan(&caller(root, &mailbox), false)
        .unwrap();
    state.observe(&look.mark, look.empty);
    assert!(look.empty && state.empty_due(&look.mark));
    assert_ne!(first, second);

    // A lane's first registration is reported by the ledger in the same form.
    let mut lanes = reminder::PlanReminderState::default();
    lanes.observe(&look.mark, true);
    lanes.start_issued(first.clone());
    lanes.start_issued("lane:lane-9".into());
    w.runtime
        .shared
        .lanes
        .started
        .lock()
        .unwrap()
        .entry(root)
        .or_default()
        .extend([first, "lane:lane-9".to_owned()]);
    lanes.starts_registered(drain(&w));
    lanes.observe(&look.mark, true);
    assert!(lanes.empty_due(&look.mark), "a delegate and a managed lane");

    child_gate.notify_waiters();
    gate.notify_one();
    let _ = w.runtime.wait(root).await;
}

fn lane_open(id: &str, objective: &str, policy: &str) -> providers::ChatResponse {
    tool_response(
        id,
        "lane_open",
        json!({"brief": {
            "objective": objective,
            "inputs": [],
            "deliverables": ["artifact"],
            "acceptance_criteria": ["reviewed"],
            "constraints": [],
            "report_policy": policy,
        }}),
    )
}

/// A detached lane gets no leaf, so the plan stays empty however many are opened; but it is not
/// an assignment the plan could have held either, so two of them, both registered, are not
/// the two starts of an empty plan. Opened through the real `lane_open` tool.
#[tokio::test]
async fn two_registered_detached_lanes_leave_the_plan_empty_and_the_root_unreminded() {
    let mut w = World::new();
    let gate = w.gate("ROOT").await;
    w.script(
        "ROOT",
        [
            vec![
                lane_open("l1", "DETACHED one", "detached"),
                lane_open("l2", "DETACHED two", "detached"),
            ],
            plan_reads(1, 3),
            vec![done()],
        ]
        .concat(),
    )
    .await;
    let root = w.start_root();
    // The lead is held at each request: the lane starts are registered before it goes on.
    wait_root_requests(&w, 1).await;
    for sent in 2..=3 {
        gate.notify_one();
        wait_root_requests(&w, sent).await;
    }
    let mut created = 0;
    while created < 2 {
        let event = w.events.recv().await.expect("the bus stays open");
        if matches!(
            event.kind,
            EventKind::Ledger(event_bus::LedgerEvent::LaneCreated { .. })
        ) {
            created += 1;
        }
    }
    assert_eq!(w.revision(), 0, "a detached lane has no leaf");
    let total = 2 + 3 + 1;
    let mut sent = 3;
    while sent < total {
        gate.notify_one();
        sent += 1;
        wait_root_requests(&w, sent).await;
    }
    gate.notify_one();
    let _ = w.runtime.wait(root).await;
    assert_eq!(
        reminders_seen(&w.requests_of("ROOT").await),
        0,
        "no reminder after two detached starts"
    );
    assert_eq!(w.revision(), 0);
}
