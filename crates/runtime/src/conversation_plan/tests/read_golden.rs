//! The bytes `plan_read` returns to the model, pinned for plans whose leaves follow a run or a
//! lane. The model never sees a link, so the host's own link read must not change them.
use super::*;
use event_bus::PlanTaskStatus;
use storage::conversation_plan::{
    PlanLinkBind, PlanLinkKind, PlanLinkSource, PlanLinkTarget, PlanOperation, PlanUpdate,
    plan_id_for_thread,
};

const THREAD: &str = "thread";

/// Compares `actual` with the stored golden. `EVORCH_UPDATE_GOLDEN=<dir>` rewrites the file
/// in `<dir>` instead, to regenerate a golden on purpose.
fn golden(actual: &Value, name: &str, stored: &str) {
    if let Ok(dir) = std::env::var("EVORCH_UPDATE_GOLDEN") {
        std::fs::write(format!("{dir}/{name}.json"), format!("{actual}\n")).unwrap();
        return;
    }
    assert_eq!(actual.to_string(), stored.trim_end(), "golden {name}");
}

fn add(client_ref: String, title: String) -> PlanOperation {
    PlanOperation::Add {
        client_ref,
        parent: None,
        position: None,
        title,
        description: None,
        weight: None,
        status: None,
    }
}

fn add_leaves(f: &Fixture, titles: Vec<String>) {
    let mut revision = 0;
    for chunk in titles.chunks(20) {
        let operations = chunk
            .iter()
            .enumerate()
            .map(|(n, title)| add(format!("r{revision}-{n}"), title.clone()))
            .collect();
        let applied = f
            .storage
            .handle()
            .update_conversation_plan(PlanUpdate {
                thread_id: THREAD.into(),
                expected_revision: revision,
                source_run_id: None,
                operations,
            })
            .unwrap();
        revision = applied.revision;
    }
}

fn link(f: &Fixture, kind: PlanLinkKind, source_id: &str, generation: u64, n: u32) {
    f.storage
        .handle()
        .bind_conversation_plan_link(PlanLinkBind {
            thread_id: THREAD.into(),
            source: PlanLinkSource {
                kind,
                source_id: source_id.into(),
                parent_run_id: None,
                generation,
            },
            target: PlanLinkTarget::Existing {
                task_id: format!("{}:{n}", plan_id_for_thread(THREAD)),
            },
            initial_status: PlanTaskStatus::Pending,
            stamp: 0,
        })
        .unwrap();
}

fn tree(f: &Fixture, run: RunId, input: Value) -> Value {
    tools::read(&f.runtime, &f.caller(run, &f.mailbox(run)), input).unwrap()
}

#[tokio::test]
async fn plan_read_bytes_do_not_change_with_links() {
    let f = Fixture::new();
    let run = f.start(THREAD).await;
    add_leaves(&f, vec!["alpha".into(), "bravo".into(), "charlie".into()]);
    link(&f, PlanLinkKind::Delegate, "run-golden", 0, 1);
    link(&f, PlanLinkKind::Lane, "lane-golden:1", 1, 2);
    let first = tree(&f, run, json!({"view":"tree","limit":2}));
    golden(
        &first,
        "plan_read_links_first",
        include_str!("golden/plan_read_links_first.json"),
    );
    let second = tree(
        &f,
        run,
        json!({"view":"tree","limit":2,"cursor":first["next_cursor"]}),
    );
    golden(
        &second,
        "plan_read_links_second",
        include_str!("golden/plan_read_links_second.json"),
    );
    f.stop(run).await;
}

#[tokio::test]
async fn plan_read_pages_are_cut_at_the_same_place_with_links() {
    let f = Fixture::new();
    let run = f.start(THREAD).await;
    let titles = (1..=40)
        .map(|n| format!("{n:02}-{}", "x".repeat(247)))
        .collect();
    add_leaves(&f, titles);
    link(&f, PlanLinkKind::Delegate, "run-golden-3", 0, 3);
    link(&f, PlanLinkKind::Delegate, "run-golden-7", 0, 7);
    link(&f, PlanLinkKind::Lane, "lane-golden-11:1", 1, 11);
    let first = tree(&f, run, json!({"view":"tree"}));
    let shown = first["nodes"].as_array().unwrap().len();
    assert!(
        shown < 50,
        "the 12 KiB cut, not the node limit, ends the page"
    );
    assert!(first["next_cursor"].is_string());
    golden(
        &first,
        "plan_read_links_pages_first",
        include_str!("golden/plan_read_links_pages_first.json"),
    );
    let second = tree(
        &f,
        run,
        json!({"view":"tree","cursor":first["next_cursor"]}),
    );
    golden(
        &second,
        "plan_read_links_pages_second",
        include_str!("golden/plan_read_links_pages_second.json"),
    );
    f.stop(run).await;
}
