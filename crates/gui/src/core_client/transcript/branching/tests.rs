use super::*;
use crate::core_client::branches::Branching;
use workbench_protocol::namespaces::workspace::ThreadDetail;
use workbench_protocol::{ids::PageCursor, wire::Revision};

fn thread(id: &str, origin: Option<(&str, &str, u64)>, lane: bool) -> ThreadSummary {
    serde_json::from_value(serde_json::json!({
        "id": id, "project": "p", "title": format!("title {id}"), "state": "idle",
        "lane": lane,
        "branch_origin": origin.map(|(parent, run, len)| serde_json::json!({
            "parent_thread": parent,
            "point": {"source_run_id": run, "context_len": len.to_string()},
        })),
        "revision": "1", "updated_at": "1",
    }))
    .unwrap()
}

fn run(id: &str, thread: &str, role: &str, parent: Option<&str>) -> RunSummary {
    serde_json::from_value(serde_json::json!({
        "id": id, "thread": thread, "role": role, "phase": "done",
        "revision": "1", "parent_run": parent,
    }))
    .unwrap()
}

fn row(thread: &str, run: &str, index: u64, role: &str, len: Option<u64>) -> CommittedMessage {
    serde_json::from_value(serde_json::json!({
        "thread": thread, "run": run, "index": index.to_string(), "role": role,
        "content": {"type": "inline", "payload": {"text": format!("{run}#{index}")}},
        "context_len": len.map(|len| len.to_string()),
    }))
    .unwrap()
}

fn page(items: Vec<CommittedMessage>, older: Option<&str>) -> Page<CommittedMessage> {
    Page {
        items,
        next_cursor: older.map(|cursor| PageCursor::new(cursor).unwrap()),
        snapshot_revision: Revision(1),
    }
}

/// The parent's two turns: a user message, a reply and a boundary each.
fn parent_rows() -> Vec<CommittedMessage> {
    vec![
        row("parent", "run-p", 0, "user", None),
        row("parent", "run-p", 1, "assistant", None),
        row("parent", "run-p", 2, "turn_boundary", Some(2)),
        row("parent", "run-p", 3, "user", None),
        row("parent", "run-p", 4, "assistant", None),
        row("parent", "run-p", 5, "turn_boundary", Some(5)),
    ]
}

fn cache_with_parent() -> Cache {
    let mut cache = Cache::default();
    cache
        .threads
        .insert("parent".into(), thread("parent", None, false));
    cache
        .runs
        .insert("run-p".into(), run("run-p", "parent", "worker", None));
    cache.history_page("parent", page(parent_rows(), None), false);
    cache
}

fn add_branch(cache: &mut Cache, id: &str, parent: &str, run: &str, len: u64) {
    cache
        .threads
        .insert(id.into(), thread(id, Some((parent, run, len)), false));
    cache.history_page(id, page(Vec::new(), None), false);
}

fn id(value: &str) -> ThreadId {
    ThreadId::new(value).unwrap()
}

fn keys(rows: &[&CommittedMessage]) -> Vec<(String, u64)> {
    rows.iter()
        .map(|m| (m.run.to_string(), m.index.get()))
        .collect()
}

fn keyed(rows: &[(&str, u64)]) -> Vec<(String, u64)> {
    rows.iter()
        .map(|(run, index)| ((*run).to_string(), *index))
        .collect()
}

fn ready(inheritance: Inheritance<'_>) -> (Vec<(String, u64)>, ThreadId) {
    match inheritance {
        Inheritance::Ready { rows, top } => (keys(&rows), top.clone()),
        other => panic!("not ready: {other:?}"),
    }
}

// Given: a parent with two completed turns, and a branch of the first
// Then: the branch inherits the parent's rows through the first boundary and nothing of the
//       second turn, and a conversation that is not a branch inherits nothing
#[test]
fn a_branch_inherits_through_its_point_and_not_the_parents_next_turn() {
    let mut cache = cache_with_parent();
    add_branch(&mut cache, "child", "parent", "run-p", 2);
    let (rows, top) = ready(inheritance(&cache, &id("child")));
    assert_eq!(rows, keyed(&[("run-p", 0), ("run-p", 1), ("run-p", 2)]));
    assert_eq!(top, id("parent"));
    assert_eq!(inheritance(&cache, &id("parent")), Inheritance::None);
}

// Given: the parent keeps working after the branch was made
// Then: the rows it commits afterwards never reach the branch's inherited rows
#[test]
fn rows_the_parent_commits_later_stay_out_of_the_branch() {
    let mut cache = cache_with_parent();
    add_branch(&mut cache, "child", "parent", "run-p", 2);
    cache
        .history
        .get_mut("parent")
        .unwrap()
        .push(row("parent", "run-p", 6, "user", None));
    let (rows, _) = ready(inheritance(&cache, &id("child")));
    assert_eq!(rows.len(), 3);
}

// Given: the branch point lies in an older page of the parent that is not read
// When: the first page is asked for, answered, and the older one asked for and read
// Then: the page pulled is the first, then the next older one while the point is missing,
//       nothing while a page is on its way, and the rows appear once the point is in
#[test]
fn an_old_branch_point_pulls_older_pages_until_it_is_found() {
    let mut cache = Cache::default();
    cache
        .threads
        .insert("parent".into(), thread("parent", None, false));
    cache
        .runs
        .insert("run-p".into(), run("run-p", "parent", "worker", None));
    add_branch(&mut cache, "child", "parent", "run-p", 2);
    let (child, parent) = (id("child"), id("parent"));
    assert_eq!(
        inheritance(&cache, &child),
        Inheritance::Reading(Some(Pull::First(parent.clone())))
    );
    cache.history_requested("parent");
    assert_eq!(inheritance(&cache, &child), Inheritance::Reading(None));
    let newest = parent_rows().split_off(3);
    cache.history_page("parent", page(newest, Some("older")), false);
    assert_eq!(
        inheritance(&cache, &child),
        Inheritance::Reading(Some(Pull::Older(parent.clone())))
    );
    cache.older_asked("parent");
    assert_eq!(inheritance(&cache, &child), Inheritance::Reading(None));
    let oldest = parent_rows()[..3].to_vec();
    cache.history_page("parent", page(oldest, None), true);
    let (rows, _) = ready(inheritance(&cache, &child));
    assert_eq!(rows.last(), Some(&("run-p".to_string(), 2)));
    assert_eq!(pull(&cache, &child), None);
}

// Given: the parent's older page was refused because its cursor went stale (the thread's runs
//        changed), midway through the search for the branch point
// When: the inheritance is retried
// Then: the retry reads the parent's newest page again, the search goes on from the new cursor
//       to the same point, and a parent that no longer holds the point is reported, never
//       replaced by its latest rows
#[test]
fn a_stale_cursor_of_the_parent_is_retried_from_its_newest_page() {
    let (child, parent) = (id("child"), id("parent"));
    let mut cache = Cache::default();
    cache
        .threads
        .insert("parent".into(), thread("parent", None, false));
    cache
        .runs
        .insert("run-p".into(), run("run-p", "parent", "worker", None));
    add_branch(&mut cache, "child", "parent", "run-p", 2);
    cache.history_requested("parent");
    cache.history_page(
        "parent",
        page(parent_rows().split_off(3), Some("stale")),
        false,
    );
    cache.older_asked("parent");
    cache.older_failed("parent");
    assert_eq!(pull(&cache, &child), None, "nothing is asked for by itself");
    let retry = match inheritance(&cache, &child) {
        Inheritance::Unreadable { retry, .. } => retry,
        other => panic!("{other:?}"),
    };
    assert_eq!(retry, Some(Pull::First(parent.clone())));

    cache.history_requested("parent");
    assert_eq!(inheritance(&cache, &child), Inheritance::Reading(None));
    cache.history_page(
        "parent",
        page(parent_rows().split_off(3), Some("fresh")),
        false,
    );
    assert_eq!(pull(&cache, &child), Some(Pull::Older(parent.clone())));
    cache.older_asked("parent");
    cache.history_page("parent", page(parent_rows()[..3].to_vec(), None), true);
    let (rows, _) = ready(inheritance(&cache, &child));
    assert_eq!(rows.last(), Some(&("run-p".to_string(), 2)));

    // The same search against a parent without the point ends in a report.
    let mut cache = cache_with_parent();
    add_branch(&mut cache, "child", "parent", "run-missing", 2);
    cache.history_requested("parent");
    cache.history_page(
        "parent",
        page(parent_rows().split_off(3), Some("fresh")),
        false,
    );
    cache.older_asked("parent");
    cache.history_page("parent", page(parent_rows()[..3].to_vec(), None), true);
    assert!(matches!(
        inheritance(&cache, &child),
        Inheritance::Unreadable { retry: None, .. }
    ));
}

// Given: a branch whose own newest page fills the view and has older pages not read, and a
//        parent whose pages are not read either
// Then: nothing of the parent is shown above the gap, the gap is named, and the parent's
//       pages are asked for one after another without any scrolling of the branch, until the
//       branch point is found; once the branch's own older rows are read the rows appear
#[test]
fn a_branch_with_unread_rows_of_its_own_still_reads_what_it_inherits() {
    let mut cache = Cache::default();
    cache
        .threads
        .insert("parent".into(), thread("parent", None, false));
    cache
        .runs
        .insert("run-p".into(), run("run-p", "parent", "worker", None));
    add_branch(&mut cache, "child", "parent", "run-p", 2);
    cache.history_page(
        "child",
        page(vec![row("child", "run-c", 0, "user", None)], Some("older")),
        false,
    );
    let (child, parent) = (id("child"), id("parent"));
    assert_eq!(inheritance(&cache, &child), Inheritance::OwnUnread);
    assert_eq!(pull(&cache, &child), Some(Pull::First(parent.clone())));
    cache.history_requested("parent");
    assert_eq!(pull(&cache, &child), None);
    cache.history_page(
        "parent",
        page(parent_rows().split_off(3), Some("older")),
        false,
    );
    assert_eq!(pull(&cache, &child), Some(Pull::Older(parent.clone())));
    cache.older_asked("parent");
    cache.history_page("parent", page(parent_rows()[..3].to_vec(), None), true);
    assert_eq!(pull(&cache, &child), None);
    assert_eq!(inheritance(&cache, &child), Inheritance::OwnUnread);
    cache.history_page(
        "child",
        page(vec![row("child", "run-c", 0, "user", None)], None),
        true,
    );
    let (rows, _) = ready(inheritance(&cache, &child));
    assert_eq!(rows.last(), Some(&("run-p".to_string(), 2)));
}

fn with_child_turn(cache: &mut Cache, older: Option<&str>) {
    add_branch(cache, "child", "parent", "run-p", 2);
    cache
        .runs
        .insert("run-c".into(), run("run-c", "child", "worker", None));
    cache.history_page(
        "child",
        page(
            vec![
                row("child", "run-c", 0, "user", None),
                row("child", "run-c", 1, "assistant", None),
                row("child", "run-c", 2, "turn_boundary", Some(4)),
                row("child", "run-c", 3, "user", None),
            ],
            older,
        ),
        false,
    );
}

// Given: a branch of a branch, each made at the first turn of its parent
// Then: the rows are the grandparent's through its point, then the parent's own through its
//       point, in that order, and the older pages above them are the grandparent's
#[test]
fn a_grandchild_inherits_each_ancestor_through_its_point() {
    let mut cache = cache_with_parent();
    with_child_turn(&mut cache, None);
    add_branch(&mut cache, "grandchild", "child", "run-c", 4);
    let (rows, top) = ready(inheritance(&cache, &id("grandchild")));
    assert_eq!(
        rows,
        keyed(&[
            ("run-p", 0),
            ("run-p", 1),
            ("run-p", 2),
            ("run-c", 0),
            ("run-c", 1),
            ("run-c", 2)
        ])
    );
    assert_eq!(top, id("parent"));
}

// Given: an intermediate branch whose own history has older pages
// Then: the grandchild pulls them first, so no gap sits between the rows of two ancestors
#[test]
fn an_intermediate_branch_is_read_whole() {
    let mut cache = cache_with_parent();
    with_child_turn(&mut cache, Some("older"));
    add_branch(&mut cache, "grandchild", "child", "run-c", 4);
    assert_eq!(
        inheritance(&cache, &id("grandchild")),
        Inheritance::Reading(Some(Pull::Older(id("child"))))
    );
}

// Given: a point the parent never had, a parent the projection lacks, branches that loop,
//        and a parent whose first page failed
// Then: each is reported rather than replaced by the parent's latest rows; only a failed
//       page offers a retry
#[test]
fn an_unreadable_inheritance_is_reported_not_replaced() {
    let mut cache = cache_with_parent();
    add_branch(&mut cache, "elsewhere", "parent", "run-p", 4);
    add_branch(&mut cache, "orphan", "gone", "run-x", 2);
    cache
        .threads
        .insert("a".into(), thread("a", Some(("b", "run-p", 2)), false));
    cache
        .threads
        .insert("b".into(), thread("b", Some(("a", "run-p", 2)), false));
    cache.history_page("a", page(Vec::new(), None), false);
    cache.history_page("b", page(Vec::new(), None), false);
    for thread in ["elsewhere", "orphan", "a"] {
        assert!(
            matches!(
                inheritance(&cache, &id(thread)),
                Inheritance::Unreadable { retry: None, .. }
            ),
            "{thread}"
        );
    }
    let mut cache = Cache::default();
    cache
        .threads
        .insert("parent".into(), thread("parent", None, false));
    add_branch(&mut cache, "child", "parent", "run-p", 2);
    cache.history_failed("parent");
    let retry = match inheritance(&cache, &id("child")) {
        Inheritance::Unreadable { retry, .. } => retry,
        other => panic!("{other:?}"),
    };
    assert_eq!(retry, Some(Pull::First(id("parent"))));
    assert_eq!(pull(&cache, &id("child")), None);
}

fn footers<'a>(
    cache: &'a Cache,
    branching: &'a Branching,
    project: &'a ProjectId,
    shown: &'a ThreadId,
    details: &'a BTreeMap<String, ThreadDetail>,
) -> Footers<'a> {
    let view = BranchView {
        project,
        branching,
        details,
    };
    Footers::new(cache, view, shown)
}

/// What the workspace read of `id`: a thread of the given lineage (none: a conversation of
/// its own).
fn details(entries: &[(&str, Option<&str>)]) -> BTreeMap<String, ThreadDetail> {
    entries
        .iter()
        .map(|(id, lineage)| {
            let detail = serde_json::from_value(serde_json::json!({
                "thread": id, "project": "p", "title": id,
                "lineage": lineage,
                "model_choice": {"type": "role_default"}, "extra_read_dirs": [],
                "archived": false, "pinned": false,
                "revision": "1",
            }))
            .unwrap();
            ((*id).to_owned(), detail)
        })
        .collect()
}

fn point(run: &str, len: u64) -> Point {
    Point {
        run: RunId::new(run).unwrap(),
        context_len: MessageCount(len),
    }
}

// Given: a turn with two forks, a fork of another turn, a fork of the same point in another
//        project, and a thread that carries no branch origin (an old rewind)
// Then: the versions of the turn are its owner and exactly its two forks in id order
#[test]
fn the_versions_of_a_turn_are_its_owner_and_its_forks() {
    let mut cache = cache_with_parent();
    add_branch(&mut cache, "fork-b", "parent", "run-p", 2);
    add_branch(&mut cache, "fork-a", "parent", "run-p", 2);
    add_branch(&mut cache, "later-turn", "parent", "run-p", 5);
    add_branch(&mut cache, "foreign", "parent", "run-p", 2);
    cache.threads.get_mut("foreign").unwrap().project = ProjectId::new("other").unwrap();
    cache
        .threads
        .insert("rewind".into(), thread("rewind", None, false));
    let (branching, project) = (Branching::default(), ProjectId::new("p").unwrap());
    let shown = id("parent");
    let details = details(&[("parent", None)]);
    let footers = footers(&cache, &branching, &project, &shown, &details);
    let versions = |point: &Point| {
        footers
            .versions(&id("parent"), point)
            .iter()
            .map(|v| v.id.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(versions(&point("run-p", 2)), ["parent", "fork-a", "fork-b"]);
    assert_eq!(versions(&point("run-p", 5)), ["parent", "later-turn"]);
    assert_eq!(versions(&point("run-p", 4)), ["parent"]);
}

// Given: a turn owned by an old rewind (and by a thread whose detail is not read yet), each
//        with two forks of the turn
// Then: the owner is not among the versions, only its forks are; a conversation of its own
//       whose detail names no lineage still is
#[test]
fn an_old_rewind_or_an_unread_owner_is_not_listed_as_the_original_version() {
    let mut cache = cache_with_parent();
    for owner in ["rewound", "unread"] {
        cache
            .threads
            .insert(owner.into(), thread(owner, None, false));
        for fork in ["a", "b"] {
            add_branch(&mut cache, &format!("{owner}-{fork}"), owner, "run-p", 2);
        }
    }
    let (branching, project) = (Branching::default(), ProjectId::new("p").unwrap());
    let shown = id("parent");
    let details = details(&[("parent", None), ("rewound", Some("rewind"))]);
    let footers = footers(&cache, &branching, &project, &shown, &details);
    let versions = |owner: &str| {
        footers
            .versions(&id(owner), &point("run-p", 2))
            .iter()
            .map(|v| v.id.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(versions("rewound"), ["rewound-a", "rewound-b"]);
    assert_eq!(versions("unread"), ["unread-a", "unread-b"]);
    assert_eq!(versions("parent"), ["parent"]);
}

// Given: boundary rows of a root worker run, a subagent run, an advisor run, a run the cache
//        does not know, a lane's thread, and a row that is not a boundary
// Then: only the root Worker or Orchestrator run in a conversation that is not a lane's
//       gets a footer
#[test]
fn only_a_completed_turn_of_a_root_chat_outside_a_lane_gets_a_footer() {
    let mut cache = cache_with_parent();
    for (id, role, parent) in [
        ("run-sub", "worker", Some("run-p")),
        ("run-adv", "advisor", None),
        ("run-orc", "orchestrator", None),
    ] {
        cache
            .runs
            .insert(id.into(), run(id, "parent", role, parent));
    }
    cache
        .threads
        .insert("lane".into(), thread("lane", None, true));
    cache
        .runs
        .insert("run-lane".into(), run("run-lane", "lane", "worker", None));
    let (branching, project) = (Branching::default(), ProjectId::new("p").unwrap());
    let shown = id("parent");
    let details = details(&[("parent", None)]);
    let footers = footers(&cache, &branching, &project, &shown, &details);
    let boundary = |thread: &str, run: &str| row(thread, run, 2, "turn_boundary", Some(2));
    assert!(footers.wants(&boundary("parent", "run-p")));
    assert!(footers.wants(&boundary("parent", "run-orc")));
    assert!(!footers.wants(&boundary("parent", "run-sub")));
    assert!(!footers.wants(&boundary("parent", "run-adv")));
    assert!(!footers.wants(&boundary("parent", "run-unknown")));
    assert!(!footers.wants(&boundary("lane", "run-lane")));
    assert!(!footers.wants(&row("parent", "run-p", 1, "assistant", None)));
}

// Given: the versions of a turn as seen from the owner, a fork, a thread that inherits the turn
//        and a grandchild, with the owner listed or an old rewind
// Then: two or more are offered; a lone one only when the owner is not listed and it is not
//       the thread shown
#[test]
fn versions_are_offered_by_what_can_be_chosen_not_by_who_is_shown() {
    let mut cache = cache_with_parent();
    cache
        .threads
        .insert("rewound".into(), thread("rewound", None, false));
    for (fork, owner) in [("fa", "rewound"), ("fb", "rewound"), ("pa", "parent")] {
        add_branch(&mut cache, fork, owner, "run-p", 2);
    }
    cache.threads.insert(
        "grand".into(),
        thread("grand", Some(("fb", "run-p", 5)), false),
    );
    let (branching, project) = (Branching::default(), ProjectId::new("p").unwrap());
    let details = details(&[("parent", None), ("rewound", Some("rewind"))]);
    let offered = |shown: &str, owner: &str| {
        let shown = id(shown);
        let footers = footers(&cache, &branching, &project, &shown, &details);
        let versions = footers.versions(&id(owner), &point("run-p", 2));
        footers.offers_versions(&id(owner), &versions)
    };
    // An owner that is not a rewind: two versions are a choice from anywhere, a lone owner is
    // not, even where the turn is inherited.
    assert!(offered("parent", "parent"));
    assert!(offered("pa", "parent"));
    assert!(offered("grand", "parent"));
    let mut lone = cache.clone();
    lone.threads.remove("pa");
    let lone_offered = |shown: &str| {
        let shown = id(shown);
        let footers = footers(&lone, &branching, &project, &shown, &details);
        let versions = footers.versions(&id("parent"), &point("run-p", 2));
        footers.offers_versions(&id("parent"), &versions)
    };
    assert!(!lone_offered("parent"));
    assert!(!lone_offered("grand"));
    // An old rewind owner: its two forks, from the rewind, a fork and a grandchild.
    assert!(offered("rewound", "rewound"));
    assert!(offered("fa", "rewound"));
    assert!(offered("grand", "rewound"));
    // A lone fork of an old rewind: offered to all but itself.
    let mut one = cache.clone();
    one.threads.remove("fb");
    let one_offered = |shown: &str| {
        let shown = id(shown);
        let footers = footers(&one, &branching, &project, &shown, &details);
        let versions = footers.versions(&id("rewound"), &point("run-p", 2));
        footers.offers_versions(&id("rewound"), &versions)
    };
    assert!(one_offered("rewound"));
    assert!(one_offered("grand"));
    assert!(!one_offered("fa"));
}

// Given: a branch point found in the parent's second page, the view read on to older pages
//        above it, and then an older read refused
// When: the parent is read again from its newest page
// Then: once the point is found again the pages back to the oldest row held before are asked
//       for one by one by themselves, then the page whose read failed, and nothing beyond;
//       a second failure on the way keeps the old target
#[test]
fn rows_read_before_a_failure_are_read_back_after_the_newest_page_is_read_again() {
    let (child, parent) = (id("child"), id("parent"));
    let mut cache = cache_with_parent();
    add_branch(&mut cache, "child", "parent", "run-p", 2);
    let rows = parent_rows();
    cache.history_requested("parent");
    cache.history_page("parent", page(rows[4..].to_vec(), Some("a")), false);
    for (slice, next) in [(2..4, "c"), (1..2, "d")] {
        cache.older_asked("parent");
        cache.history_page("parent", page(rows[slice].to_vec(), Some(next)), true);
    }
    assert_eq!(pull(&cache, &child), None, "everything asked for is read");
    assert!(!cache.regains("parent"));

    cache.older_asked("parent");
    cache.older_failed("parent");
    cache.history_requested("parent");
    cache.history_page("parent", page(rows[4..].to_vec(), Some("a")), false);
    assert_eq!(pull(&cache, &child), Some(Pull::Older(parent.clone())));
    cache.older_asked("parent");
    cache.history_page("parent", page(rows[2..4].to_vec(), Some("c")), true);
    assert!(matches!(
        inheritance(&cache, &child),
        Inheritance::Ready { .. }
    ));
    assert_eq!(pull(&cache, &child), Some(Pull::Older(parent.clone())));

    // A failure on the way: the target stays, and the next restart reaches it.
    cache.older_asked("parent");
    cache.older_failed("parent");
    assert_eq!(pull(&cache, &child), None);
    cache.history_requested("parent");
    cache.history_page("parent", page(rows[4..].to_vec(), Some("a")), false);
    cache.older_asked("parent");
    cache.history_page("parent", page(rows[2..4].to_vec(), Some("c")), true);
    assert_eq!(pull(&cache, &child), Some(Pull::Older(parent.clone())));
    cache.older_asked("parent");
    cache.history_page("parent", page(rows[1..2].to_vec(), Some("d")), true);
    // The page whose read failed is read once more, and the reading back ends with it.
    assert_eq!(pull(&cache, &child), Some(Pull::Older(parent.clone())));
    cache.older_asked("parent");
    cache.history_page("parent", page(rows[0..1].to_vec(), None), true);
    assert_eq!(pull(&cache, &child), None);
    assert!(!cache.regains("parent"));
}

fn lane_notice(thread: &str, run: &str, index: u64) -> CommittedMessage {
    let mut notice = row(thread, run, index, "agent_input", None);
    notice.agent_input = Some(
        serde_json::from_value(serde_json::json!({
            "kind": "lane_notification", "topic": "ready", "lane": "lane-run-2",
        }))
        .unwrap(),
    );
    notice
}

// G12. Given: a conversation whose lane notifications stand on both sides of a completed turn's
//      boundary, and a branch made there that has a notification of its own
// Then: the branch inherits the ones before the boundary and none after it, the group the
//       boundary cuts holds only those, and the branch's own does not join it
#[test]
fn a_branch_inherits_the_agent_inputs_before_its_point_only() {
    let mut cache = cache_with_parent();
    let mut rows = vec![
        row("parent", "run-p", 0, "user", None),
        row("parent", "run-p", 1, "assistant", None),
        lane_notice("parent", "run-p", 2),
        lane_notice("parent", "run-p", 3),
        row("parent", "run-p", 4, "turn_boundary", Some(4)),
        lane_notice("parent", "run-p", 5),
        row("parent", "run-p", 6, "assistant", None),
    ];
    cache.history_page("parent", page(rows.clone(), None), false);
    let groups = |rows: &[&CommittedMessage]| {
        super::super::items(rows)
            .into_iter()
            .filter_map(|item| match item {
                super::super::Item::Inputs(rows) => Some(keys(&rows)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let whole: Vec<_> = rows.iter().collect();
    assert_eq!(
        groups(&whole),
        [keyed(&[("run-p", 2), ("run-p", 3), ("run-p", 5)])]
    );

    add_branch(&mut cache, "child", "parent", "run-p", 4);
    let child = id("child");
    let (inherited, _) = ready(inheritance(&cache, &child));
    assert_eq!(
        inherited,
        keyed(&(0..=4).map(|i| ("run-p", i)).collect::<Vec<_>>())
    );

    let own = lane_notice("child", "run-c", 0);
    cache
        .runs
        .insert("run-c".into(), run("run-c", "child", "orchestrator", None));
    cache.history_page("child", page(vec![own], None), false);
    let inherited = inheritance(&cache, &child);
    let shown: Vec<_> = super::super::thread_rows(&cache, &child, &inherited).collect();
    assert_eq!(
        groups(&shown),
        [keyed(&[("run-p", 2), ("run-p", 3)]), keyed(&[("run-c", 0)])]
    );

    // What the parent is told later never reaches the branch.
    rows.push(lane_notice("parent", "run-p", 7));
    cache.history_page("parent", page(rows, None), false);
    let (inherited, _) = ready(inheritance(&cache, &child));
    assert_eq!(inherited.len(), 5);
}
