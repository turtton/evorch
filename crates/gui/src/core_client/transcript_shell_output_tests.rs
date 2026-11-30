use super::*;
use crate::core_client::{Shared, cache::Cache, connection::Action, enqueue};
use workbench_protocol::{
    events::{EventCursor, EventEnvelope, SnapshotItem, UiEvent},
    ids::SubscriptionId,
    namespaces::execution::{
        ExecutionEvent,
        shell::{MAX_RETAINED_SHELL_JOBS, ShellJobState},
    },
    wire::{InstanceEpoch, Sequence},
};

fn thread(name: &str) -> ThreadId {
    ThreadId::new(name).unwrap()
}
fn run(name: &str) -> RunId {
    RunId::new(name).unwrap()
}
fn job(thread_id: &str, run_id: &str, uid: &str, handle: &str, call: Option<&str>) -> ShellJobView {
    ShellJobView {
        thread: thread(thread_id),
        run: run(run_id),
        job_uid: uid.into(),
        handle: handle.into(),
        source_call_id: call.map(Into::into),
        command: Some("make".into()),
        state: ShellJobState::Running,
        exit_code: None,
        observed_seq: 0,
    }
}
fn key(thread_id: &str, run_id: &str, uid: &str) -> TailKey {
    (thread(thread_id), run(run_id), uid.into())
}
fn reply(key: &TailKey, offset: u64, chunk: &str, available_from: u64) -> ShellOutput {
    ShellOutput {
        thread: key.0.clone(),
        run: key.1.clone(),
        job_uid: key.2.clone(),
        available_from,
        offset,
        chunk: chunk.into(),
        output_end: offset + chunk.len() as u64,
    }
}
fn cache_with(jobs: impl IntoIterator<Item = ShellJobView>) -> Cache {
    let mut cache = Cache::default();
    for job in jobs {
        cache.snapshot(SnapshotItem::ShellJob(job));
    }
    cache.at(EventCursor {
        core_epoch: InstanceEpoch(1),
        sequence: Sequence(0),
    });
    cache
}
fn deliver(cache: &mut Cache, sequence: u64, event: ExecutionEvent) {
    assert!(cache.event(EventEnvelope {
        subscription_id: SubscriptionId::new("sub").unwrap(),
        cursor: EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(sequence),
        },
        caused_by_request_id: None,
        event: UiEvent::Execution(event),
    }));
}
fn output_event(key: &TailKey, offset: u64, chunk: &str) -> ExecutionEvent {
    ExecutionEvent::ShellJobOutput {
        thread: key.0.clone(),
        run: key.1.clone(),
        job_uid: key.2.clone(),
        offset,
        chunk: chunk.into(),
    }
}
fn text(cache: &Cache, key: &TailKey) -> String {
    cache.shell_tails.view(key).unwrap().text.to_owned()
}

#[test]
fn a_call_or_handle_selects_a_job_only_within_its_thread_and_run_and_only_when_unique() {
    let mut catalog = JobCatalog::default();
    for job in [
        job("t", "run", "u1", "job-1", Some("start")),
        job("t", "run", "u2", "job-2", Some("other")),
        job("t", "other-run", "u3", "job-1", Some("start")),
        job("elsewhere", "run-x", "u4", "job-1", Some("start")),
        job("t", "ambiguous", "u5", "job-5", Some("dup")),
        job("t", "ambiguous", "u6", "job-6", Some("dup")),
        job("t", "late", "u7", "job-7", None),
    ] {
        catalog.insert(job);
    }
    fn found(catalog: &JobCatalog, call: &str, r: &str) -> Option<String> {
        job_of_call(catalog, &thread("t"), &run(r), call).map(|j| j.job_uid.clone())
    }
    fn by_handle(catalog: &JobCatalog, handle: &str, r: &str) -> Option<String> {
        job_of_handle(catalog, &thread("t"), &run(r), handle).map(|j| j.job_uid.clone())
    }
    assert_eq!(found(&catalog, "start", "run").as_deref(), Some("u1"));
    assert_eq!(found(&catalog, "start", "other-run").as_deref(), Some("u3"));
    assert_eq!(found(&catalog, "start", "missing"), None);
    assert_eq!(found(&catalog, "dup", "ambiguous"), None);
    assert_eq!(found(&catalog, "anything", "late"), None);
    assert_eq!(
        job_of_call(&catalog, &thread("t"), &run("run-x"), "start"),
        None,
        "the job of another thread is not this thread's"
    );
    assert_eq!(by_handle(&catalog, "job-2", "run").as_deref(), Some("u2"));
    assert_eq!(
        by_handle(&catalog, "job-1", "other-run").as_deref(),
        Some("u3")
    );
    assert_eq!(by_handle(&catalog, "job-9", "run"), None);
    catalog.insert(job("t", "run", "u8", "job-2", None));
    assert_eq!(
        by_handle(&catalog, "job-2", "run"),
        None,
        "two jobs claim the handle"
    );
    catalog.insert(job("t", "late", "u7", "job-7", Some("now-known")));
    assert_eq!(found(&catalog, "now-known", "late").as_deref(), Some("u7"));
}

#[test]
fn stream_before_the_read_answer_and_after_it_merge_and_other_jobs_never_mix() {
    let a = key("t", "run", "a");
    let b = key("t", "run", "b");
    let mut cache = cache_with([
        job("t", "run", "a", "job-1", Some("c1")),
        job("t", "run", "b", "job-2", Some("c2")),
    ]);
    deliver(&mut cache, 1, output_event(&a, 0, "not asked for"));
    assert!(!cache.shell_tails.contains(&a), "output is kept on request");
    assert!(cache.shell_output_begin(&a));
    assert!(cache.shell_output_begin(&b));
    assert_eq!(*cache.shell_tails.view(&a).unwrap().read, ReadState::Asked);
    deliver(&mut cache, 2, output_event(&a, 3, "def"));
    deliver(&mut cache, 3, output_event(&b, 0, "other"));
    cache.shell_tails.read(reply(&a, 0, "abcde", 0));
    assert_eq!(text(&cache, &a), "abcdef");
    assert_eq!(*cache.shell_tails.view(&a).unwrap().read, ReadState::Done);
    deliver(&mut cache, 4, output_event(&a, 0, "abcdef"));
    deliver(&mut cache, 5, output_event(&a, 6, "ghi"));
    assert_eq!(text(&cache, &a), "abcdefghi");
    assert_eq!(text(&cache, &b), "other");
}

#[test]
fn a_missing_start_and_the_retention_limit_are_reported_as_a_gap() {
    let a = key("t", "run", "a");
    let mut cache = cache_with([job("t", "run", "a", "job-1", Some("c"))]);
    assert!(cache.shell_output_begin(&a));
    cache.shell_tails.read(reply(&a, 0, "abc", 0));
    assert!(!cache.shell_tails.view(&a).unwrap().gap);
    deliver(&mut cache, 1, output_event(&a, 10, "xyz"));
    assert!(
        cache.shell_tails.view(&a).unwrap().gap,
        "bytes 3..10 never arrived"
    );
    let b = key("t", "run", "b");
    cache.snapshot(SnapshotItem::ShellJob(job("t", "run", "b", "job-2", None)));
    assert!(cache.shell_output_begin(&b));
    cache.shell_tails.read(reply(&b, 10, "tail", 4));
    assert!(
        cache.shell_tails.view(&b).unwrap().gap,
        "the core dropped the start"
    );
    let huge = "界".repeat(MAX_SHELL_TAIL_BYTES);
    deliver(&mut cache, 2, output_event(&a, 13, &huge));
    let view = cache.shell_tails.view(&a).unwrap();
    assert!(view.text.len() <= MAX_SHELL_TAIL_BYTES);
    assert!(view.gap);
}

#[test]
fn a_job_is_asked_once_a_failure_stays_and_a_new_projection_starts_clean() {
    let a = key("t", "run", "a");
    let mut cache = cache_with([job("t", "run", "a", "job-1", Some("c"))]);
    assert!(!cache.shell_output_begin(&key("t", "run", "unknown")));
    assert!(cache.shell_output_begin(&a));
    assert!(!cache.shell_output_begin(&a), "two cards, one read");
    cache.shell_tails.failed(&a, "gone".into());
    assert!(!cache.shell_output_begin(&a), "no retry in this projection");
    assert_eq!(
        *cache.shell_tails.view(&a).unwrap().read,
        ReadState::Failed("gone".into())
    );
    let mut next = cache_with([job("t", "run", "a", "job-1", Some("c"))]);
    assert!(next.shell_output_begin(&a), "the next projection asks once");
}

#[test]
fn retired_jobs_take_their_output_and_read_state_with_them() {
    let first = key("t", "run", "first");
    let mut cache = cache_with([job("t", "run", "first", "job-0", Some("c0"))]);
    assert!(cache.shell_output_begin(&first));
    cache.shell_tails.read(reply(&first, 0, "kept", 0));
    let mut done = job("t", "run", "first", "job-0", Some("c0"));
    done.state = ShellJobState::Completed;
    deliver(&mut cache, 1, ExecutionEvent::ShellJobChanged { job: done });
    assert_eq!(text(&cache, &first), "kept", "terminal output stays");
    for n in 0..MAX_RETAINED_SHELL_JOBS {
        let mut next = job("t", "run", &format!("n{n}"), "job-x", None);
        next.state = ShellJobState::Completed;
        deliver(
            &mut cache,
            2 + n as u64,
            ExecutionEvent::ShellJobChanged { job: next },
        );
    }
    assert!(!cache.shell_tails.contains(&first));
    assert!(cache.shell_tails.is_empty());
    assert!(
        !cache.shell_output_begin(&first),
        "a retired job is not asked"
    );
}

#[test]
fn an_answer_of_an_earlier_projection_changes_nothing() {
    let a = key("t", "run", "a");
    let mut shared = Shared::default();
    shared.replace_projection(cache_with([job("t", "run", "a", "job-1", Some("c"))]));
    let asked = shared.projection;
    assert!(shared.cache.shell_output_begin(&a));
    shared.replace_projection(cache_with([job("t", "run", "a", "job-1", Some("c"))]));
    answer(&mut shared, asked, &a, Ok(reply(&a, 0, "old", 0)));
    answer(&mut shared, asked, &a, Err("old failure".into()));
    assert!(!shared.cache.shell_tails.contains(&a));
    assert!(shared.cache.shell_output_begin(&a));
    let current = shared.projection;
    answer(&mut shared, current, &a, Ok(reply(&a, 0, "new", 0)));
    assert_eq!(text(&shared.cache, &a), "new");
}

fn shared_with(jobs: impl IntoIterator<Item = ShellJobView>, connected: bool) -> Shared {
    let mut shared = Shared::default();
    shared.replace_projection(cache_with(jobs));
    shared.connected = connected;
    shared
}
fn ask(key: &TailKey, shared: &Shared) -> Action {
    Action::ShellOutput {
        projection: shared.projection,
        request: read_request(key),
    }
}

#[test]
fn the_client_sends_one_read_per_job_and_none_while_there_is_no_session() {
    let a = key("t", "run", "a");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut shared = shared_with([job("t", "run", "a", "job-1", Some("c"))], true);
    let action = ask(&a, &shared);
    enqueue(&tx, &mut shared, action);
    let action = ask(&a, &shared);
    enqueue(&tx, &mut shared, action);
    let Ok(Action::ShellOutput {
        request,
        projection,
    }) = rx.try_recv()
    else {
        panic!("one read is sent")
    };
    assert_eq!(request.offset, 0);
    assert_eq!(request.max_bytes as usize, MAX_SHELL_TAIL_BYTES);
    assert_eq!(key_of_request(&request), a);
    assert_eq!(projection, shared.projection);
    assert!(rx.try_recv().is_err());

    let mut offline = shared_with([job("t", "run", "a", "job-1", Some("c"))], false);
    let action = ask(&a, &offline);
    enqueue(&tx, &mut offline, action);
    assert!(rx.try_recv().is_err());
    assert!(!offline.cache.shell_tails.contains(&a));
}

#[test]
fn a_refused_read_is_shown_as_unavailable_and_is_not_sent_again() {
    let a = key("t", "run", "a");
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    tx.try_send(Action::Reconnect).ok().unwrap();
    let mut shared = shared_with([job("t", "run", "a", "job-1", Some("c"))], true);
    let action = ask(&a, &shared);
    enqueue(&tx, &mut shared, action);
    assert!(matches!(
        shared.cache.shell_tails.view(&a).unwrap().read,
        ReadState::Failed(_)
    ));
    assert!(matches!(rx.try_recv(), Ok(Action::Reconnect)));
    let action = ask(&a, &shared);
    enqueue(&tx, &mut shared, action);
    assert!(rx.try_recv().is_err(), "no resend after the refusal");
}

#[test]
fn a_read_queued_before_a_resync_or_already_settled_is_not_sent() {
    let a = key("t", "run", "a");
    let mut shared = shared_with([job("t", "run", "a", "job-1", Some("c"))], true);
    let queued = shared.projection;
    assert!(!pending(&shared, queued, &a), "nothing was asked yet");
    assert!(shared.cache.shell_output_begin(&a));
    assert!(pending(&shared, queued, &a));
    shared.replace_projection(cache_with([job("t", "run", "a", "job-1", Some("c"))]));
    assert!(
        shared.cache.shell_output_begin(&a),
        "the new projection asks again"
    );
    assert!(
        !pending(&shared, queued, &a),
        "the old read must not answer for the new projection's"
    );
    let current = shared.projection;
    assert!(pending(&shared, current, &a));
    answer(&mut shared, current, &a, Ok(reply(&a, 0, "x", 0)));
    assert!(!pending(&shared, current, &a), "answered");
    let b = key("t", "run", "b");
    shared
        .cache
        .snapshot(SnapshotItem::ShellJob(job("t", "run", "b", "job-2", None)));
    assert!(shared.cache.shell_output_begin(&b));
    answer(&mut shared, current, &b, Err("refused".into()));
    assert!(!pending(&shared, current, &b), "failed");
}

#[test]
fn a_read_left_in_the_queue_when_the_session_is_lost_is_refused_and_not_resent() {
    let a = key("t", "run", "a");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut shared = shared_with([job("t", "run", "a", "job-1", Some("c"))], true);
    let action = ask(&a, &shared);
    enqueue(&tx, &mut shared, action);
    assert_eq!(
        *shared.cache.shell_tails.view(&a).unwrap().read,
        ReadState::Asked
    );
    let queued = rx.try_recv().expect("the read is queued");
    let shared = std::sync::Arc::new(std::sync::Mutex::new(shared));
    crate::core_client::connection::refuse_while_disconnected(
        &shared,
        &egui::Context::default(),
        queued,
    );
    let mut shared = shared.lock().unwrap();
    assert_eq!(
        *shared.cache.shell_tails.view(&a).unwrap().read,
        ReadState::Failed("disconnected".into())
    );
    let action = ask(&a, &shared);
    enqueue(&tx, &mut shared, action);
    assert!(rx.try_recv().is_err(), "no resend in this projection");
}
