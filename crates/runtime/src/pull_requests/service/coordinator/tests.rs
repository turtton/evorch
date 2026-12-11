use super::super::tests::*;
use super::super::{KeyState, WallClock};
use super::*;
use crate::pull_requests::{CiLogBundle, FakePullRequestLogSource, PullRequestLogSource};
use async_trait::async_trait;
use storage::lane_delivery::{LaneDeliveryOwner, LaneDestinationAction};
use storage::pull_requests::PullRequestState;
use tokio::sync::Notify;

fn target(p: &Process) -> Target {
    let l = p.state("t").primary().cloned().unwrap();
    Target {
        thread_id: "t".into(),
        key: l.key,
        link_id: l.link_id,
        link_revision: l.link_revision,
    }
}
fn snapshot(p: &Process, head: char, pending: bool) -> u64 {
    let seq = p.storage_handle.begin_pull_request_fetch(&key(1)).unwrap();
    let mut f = facts(PullRequestState::Open, failing());
    f.head_sha = head.to_string().repeat(40);
    if pending {
        f.checks.extend(running());
    }
    for c in &mut f.checks {
        c.head_sha = f.head_sha.clone();
    }
    p.storage_handle
        .commit_pull_request_fetch(&key(1), seq, f, seq as i64)
        .unwrap();
    let mut k = KeyState::new(Instant::now(), false, seq);
    k.next_due = None;
    p.service.inner().lock().keys.insert(key(1), k);
    seq
}
fn attribute(p: &Process, _t: &Target, seq: u64, head: char) {
    let mut s = p.service.inner().lock();
    s.attribution.succeeded("t");
    let h = head.to_string().repeat(40);
    s.attribution.adopt("t", 1, seq, &h, Some(&h));
}
fn notices(p: &Process) -> Vec<PrNotice> {
    p.storage_handle.pr_notices(key(1), String::new()).unwrap()
}
async fn enable(p: &Process, _t: &Target) {
    let s = p.storage_handle.pr_auto_fix_state(key(1)).unwrap();
    p.service
        .set_auto_fix("t", 1, s.policy_revision, true)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn baseline_pending_completion_and_toggle_work_without_gui_notifications() {
    let w = World::new();
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_logs(enabled(), logs.clone());
    p.link_directly("t", 1);
    let t = target(&p);
    let seq = snapshot(&p, 'a', true);
    attribute(&p, &t, seq, 'a');
    enable(&p, &t).await;
    settle().await;
    assert!(notices(&p).is_empty());
    assert!(logs.requests().is_empty());
    let seq = snapshot(&p, 'a', false);
    p.service
        .inner()
        .lock()
        .attribution
        .adopt("t", 1, seq, &"a".repeat(40), None);
    p.service.notify_changed();
    settle().await;
    assert_eq!(logs.requests().len(), 1);
    let n = notices(&p);
    assert_eq!(n.len(), 1);
    assert_eq!(n[0].phase, PrNoticePhase::Ready);
    p.service.notify_changed();
    settle().await;
    assert_eq!(logs.requests().len(), 1);
}
#[tokio::test(start_paused = true)]
async fn re_reserving_the_same_sha_after_pending_prepares_the_new_reservation() {
    let w = World::new();
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_logs(enabled(), logs.clone());
    p.link_directly("t", 1);
    let t = target(&p);
    let seq = snapshot(&p, 'a', false);
    attribute(&p, &t, seq, 'a');
    enable(&p, &t).await;
    settle().await;
    let first = notices(&p)[0].clone();
    assert_eq!(first.phase, PrNoticePhase::Ready);

    let seq = snapshot(&p, 'a', true);
    p.service
        .inner()
        .lock()
        .attribution
        .adopt("t", 1, seq, &"a".repeat(40), None);
    p.service.inner().coordinate(std::slice::from_ref(&t)).await;
    assert_eq!(notices(&p)[0].phase, PrNoticePhase::Cancelled);
    let seq = snapshot(&p, 'a', false);
    p.service
        .inner()
        .lock()
        .attribution
        .adopt("t", 1, seq, &"a".repeat(40), None);
    p.service.inner().coordinate(std::slice::from_ref(&t)).await;
    // Storage and permit stages are inline in these virtual-time fixtures; drain runnable work.
    settle().await;
    let second = notices(&p)[0].clone();
    assert_eq!(second.notice_id, first.notice_id);
    assert!(second.reservation_revision > first.reservation_revision);
    assert_eq!(second.phase, PrNoticePhase::Ready);
    assert_eq!(logs.requests().len(), 2);
    // Reevaluating the same reservation must not fetch the logs repeatedly.
    p.service.inner().coordinate(std::slice::from_ref(&t)).await;
    settle().await;
    assert_eq!(logs.requests().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn off_and_unknown_neither_reserve_nor_fetch_logs() {
    for (on, agent) in [(false, true), (true, false)] {
        let w = World::new();
        let logs = Arc::new(FakePullRequestLogSource::new());
        let p = w.process_with_logs(enabled(), logs.clone());
        p.link_directly("t", 1);
        let t = target(&p);
        let seq = snapshot(&p, 'a', false);
        if agent {
            attribute(&p, &t, seq, 'a');
        }
        if on {
            enable(&p, &t).await;
        }
        p.service.notify_changed();
        settle().await;
        assert!(notices(&p).is_empty());
        assert!(logs.requests().is_empty());
    }
}
#[tokio::test(start_paused = true)]
async fn manual_request_drives_preparation_and_manual_auto_races_share_one_sha() {
    for manual_first in [false, true] {
        let w = World::new();
        let logs = Arc::new(FakePullRequestLogSource::new());
        let p = w.process_with_logs(enabled(), logs.clone());
        p.link_directly("t", 1);
        let t = target(&p);
        let seq = snapshot(&p, 'a', manual_first);
        attribute(&p, &t, seq, 'a');
        if manual_first {
            p.service
                .request_manual_notice("t", 1, &"a".repeat(40))
                .await
                .unwrap();
            enable(&p, &t).await;
        } else {
            enable(&p, &t).await;
            settle().await;
            assert!(
                p.service
                    .request_manual_notice("t", 1, &"a".repeat(40))
                    .await
                    .is_err()
            );
        }
        settle().await;
        assert_eq!(notices(&p).len(), 1);
        assert_eq!(logs.requests().len(), 1);
        let state = p.storage_handle.pr_auto_fix_state(key(1)).unwrap();
        assert_eq!(state.used, 0);
        assert_eq!(state.reserved, u32::from(!manual_first));
    }
}
#[derive(Default)]
struct GateLogs {
    arrived: Notify,
    release: Notify,
    fake: FakePullRequestLogSource,
}
#[async_trait]
impl PullRequestLogSource for GateLogs {
    async fn fetch_failed_logs(&self, request: &LogRequest) -> CiLogBundle {
        self.arrived.notify_one();
        self.release.notified().await;
        self.fake.fetch_failed_logs(request).await
    }
}
#[tokio::test(start_paused = true)]
async fn after_logs_revalidate_off_unlink_head_closed_global_and_stop() {
    for change in ["off", "unlink", "head", "closed", "global", "stop"] {
        let w = World::new();
        let logs = Arc::new(GateLogs::default());
        let p = w.process_with_logs(enabled(), logs.clone());
        p.link_directly("t", 1);
        let t = target(&p);
        let seq = snapshot(&p, 'a', false);
        attribute(&p, &t, seq, 'a');
        enable(&p, &t).await;
        logs.arrived.notified().await;
        match change {
            "off" => {
                let s = p.storage_handle.pr_auto_fix_state(key(1)).unwrap();
                p.service
                    .set_auto_fix("t", 1, s.policy_revision, false)
                    .await
                    .unwrap();
            }
            "unlink" => {
                p.service.unlink("t", 1, None).await.unwrap();
            }
            "head" => {
                snapshot(&p, 'b', false);
            }
            "closed" => {
                let seq = p.storage_handle.begin_pull_request_fetch(&key(1)).unwrap();
                p.storage_handle
                    .commit_pull_request_fetch(
                        &key(1),
                        seq,
                        facts(PullRequestState::Closed, failing()),
                        1,
                    )
                    .unwrap();
            }
            "global" => {
                p.service
                    .update_settings(config::PullRequestsConfig {
                        auto_fix_enabled: false,
                        ..enabled()
                    })
                    .unwrap();
            }
            "stop" => {
                p.storage_handle
                    .bind_lane_delivery_destination(
                        "t".into(),
                        0,
                        LaneDeliveryOwner {
                            root_run_id: "root".into(),
                            generation: 1,
                        },
                        LaneDestinationAction::Stop,
                    )
                    .unwrap();
            }
            _ => unreachable!(),
        }
        logs.release.notify_one();
        settle().await;
        let n = notices(&p);
        assert_eq!(n.len(), 1);
        assert_eq!(
            n[0].phase,
            if change == "stop" {
                PrNoticePhase::Ready
            } else {
                PrNoticePhase::Cancelled
            },
            "{change}"
        );
    }
}
#[tokio::test(start_paused = true)]
async fn cooldown_599_600_and_reset_evaluate_only_the_latest_head() {
    let w = World::new();
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_logs(enabled(), logs.clone());
    p.link_directly("t", 1);
    let t = target(&p);
    let seq = snapshot(&p, 'a', false);
    attribute(&p, &t, seq, 'a');
    enable(&p, &t).await;
    // Fixture: policy observed after A/C's third atomic adoption (covered by A's IO
    // contracts). This test checks D reads the durable result and preserves cooldown.
    let sql = rusqlite::Connection::open(w.dir.path().join("evorch.db")).unwrap();
    sql.execute(
        "UPDATE pr_auto_fix_state SET used=3,enabled=0,cooldown_until_ns=?1",
        [w.clock.now_ns() + 600_000_000_000],
    )
    .unwrap();
    let s = p.storage_handle.pr_auto_fix_state(key(1)).unwrap();
    assert!(
        p.service
            .set_auto_fix("t", 1, s.policy_revision, true)
            .await
            .is_err()
    );
    p.service
        .reset_auto_fix_budget("t", 1, s.policy_revision, None)
        .await
        .unwrap();
    settle().await;
    w.clock.advance(599);
    tokio::time::advance(Duration::from_secs(599)).await;
    settle().await;
    assert!(logs.requests().is_empty());
    let seq = snapshot(&p, 'b', false);
    attribute(&p, &t, seq, 'b');
    p.service.notify_changed();
    settle().await;
    assert!(logs.requests().is_empty());
    w.clock.advance(1);
    tokio::time::advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(logs.requests().len(), 1);
    assert_eq!(logs.requests()[0].head_sha, "b".repeat(40));
}
#[tokio::test(start_paused = true)]
async fn restarting_recovers_reserved_work_but_not_an_unreserved_head() {
    let w = World::new();
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_logs(enabled(), logs.clone());
    p.link_directly("t", 1);
    let t = target(&p);
    let seq = snapshot(&p, 'a', false);
    attribute(&p, &t, seq, 'a');
    enable(&p, &t).await;
    let notice = p
        .service
        .inner()
        .reserve_notice(&t, PrNoticeMode::Auto, None)
        .unwrap();
    p.service.inner().lock().attribution = Default::default();
    p.service.notify_changed();
    settle().await;
    assert_eq!(
        p.storage_handle
            .pr_notice(notice.notice_id)
            .unwrap()
            .unwrap()
            .phase,
        PrNoticePhase::Ready
    );
    snapshot(&p, 'b', false);
    p.service.inner().lock().attribution = Default::default();
    p.service.notify_changed();
    settle().await;
    assert_eq!(logs.requests().len(), 1);
    assert_eq!(notices(&p).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn real_link_baseline_uses_observed_publishing_and_only_the_fresh_local_resolution() {
    use crate::pull_requests::{CheckoutMiss, CheckoutResolution, checkout::Checkout};
    use event_bus::{Event, ToolEvent};
    use serde_json::json;
    for (local, expected) in [(Some('a'), true), (Some('b'), false), (None, false)] {
        let w = World::new();
        let logs = Arc::new(FakePullRequestLogSource::new());
        let p = w.process_with_logs(enabled(), logs.clone());
        p.environment.bind("run", "t");
        p.environment
            .set_directories(vec![w.dir.path().to_path_buf()]);
        p.environment.set_resolution(match local {
            Some(h) => CheckoutResolution::Found(Checkout {
                path: w.dir.path().to_path_buf(),
                head_sha: h.to_string().repeat(40),
                remote: "origin".into(),
            }),
            None => CheckoutResolution::Missing(CheckoutMiss::ReadFailed),
        });
        p.bus.emit(Event::new(ToolEvent::ToolStarted {
            tool_name: "shell".into(),
            call_id: "push".into(),
            input: Some(json!({"command":"git push"})),
            run_id: Some("run".into()),
            parent_call_id: None,
        }));
        p.bus.emit(Event::new(ToolEvent::ToolCompleted {
            tool_name: "shell".into(),
            call_id: "push".into(),
            is_error: true,
            output: None,
            detail: Some(json!({"exit_code":0})),
            run_id: Some("run".into()),
            parent_call_id: None,
        }));
        settle().await;
        p.source.push_ok(
            &key(1),
            fetched(1, facts(PullRequestState::Open, failing())),
        );
        p.source.repeat_last();
        p.service.link("t", "turtton/evorch#1", 0).await.unwrap();
        // Even a persisted match cannot substitute for this fetch's unresolved local HEAD.
        p.storage_handle
            .record_pull_request_local_head("t", 1, &"a".repeat(40), 1)
            .unwrap();
        enable(&p, &target(&p)).await;
        settle().await;
        assert_eq!(
            logs.requests().len(),
            usize::from(expected),
            "local={local:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn destination_changes_require_confirmation_and_revision_cas() {
    let w = World::new();
    let p = w.process(enabled());
    p.link_directly("t", 1);
    let t = target(&p);
    snapshot(&p, 'a', false);
    enable(&p, &t).await;
    p.link_directly("u", 1);
    let s = p.storage_handle.pr_auto_fix_state(key(1)).unwrap();
    assert!(
        p.service
            .set_auto_fix("u", 1, s.policy_revision, true)
            .await
            .is_err()
    );
    assert!(
        p.service
            .change_auto_fix_destination("u", 1, s.policy_revision, None)
            .await
            .is_err()
    );
    let changed = p
        .service
        .change_auto_fix_destination("u", 1, s.policy_revision, Some("t".into()))
        .await
        .unwrap();
    assert_eq!(changed.destination_thread_id.as_deref(), Some("u"));
    assert!(
        p.service
            .set_auto_fix("u", 1, s.policy_revision, false)
            .await
            .is_err()
    );
    assert!(
        p.service
            .request_manual_notice("u", 1, &"b".repeat(40))
            .await
            .is_err()
    );
}
#[tokio::test(start_paused = true)]
async fn manual_does_not_resume_stop_but_is_independent_of_the_global_auto_switch() {
    let w = World::new();
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_logs(
        config::PullRequestsConfig {
            auto_fix_enabled: false,
            ..enabled()
        },
        logs.clone(),
    );
    p.link_directly("t", 1);
    let _t = target(&p);
    snapshot(&p, 'a', true);
    let owner = LaneDeliveryOwner {
        root_run_id: "root".into(),
        generation: 1,
    };
    let epoch = p
        .storage_handle
        .bind_lane_delivery_destination("t".into(), 0, owner.clone(), LaneDestinationAction::Stop)
        .unwrap();
    assert!(
        p.service
            .request_manual_notice("t", 1, &"a".repeat(40))
            .await
            .is_err()
    );
    assert!(notices(&p).is_empty());
    p.storage_handle
        .bind_lane_delivery_destination(
            "t".into(),
            epoch,
            owner,
            LaneDestinationAction::ExplicitUserResume,
        )
        .unwrap();
    p.service
        .request_manual_notice("t", 1, &"a".repeat(40))
        .await
        .unwrap();
    settle().await;
    assert_eq!(notices(&p)[0].phase, PrNoticePhase::Ready);
    assert_eq!(logs.requests().len(), 1);
}

struct DeliveryHints {
    resumes: tokio::sync::watch::Sender<u64>,
    scheduled: std::sync::Mutex<Vec<String>>,
    storage: std::sync::Mutex<Option<storage::StorageHandle>>,
    ready: Notify,
}

#[tokio::test(start_paused = true)]
async fn stale_log_completion_cannot_ready_a_replacement_manual_request() {
    let w = World::new();
    let logs = Arc::new(GateLogs::default());
    let hints = Arc::new(DeliveryHints::default());
    let p = w.process_with_delivery(enabled(), logs.clone(), hints.clone());
    *hints.storage.lock().unwrap() = Some(p.storage_handle.clone());
    p.link_directly("t", 1);
    let t = target(&p);
    let seq = snapshot(&p, 'a', false);
    attribute(&p, &t, seq, 'a');
    enable(&p, &t).await;
    logs.arrived.notified().await;
    let old = notices(&p).pop().unwrap();
    let other = storage::Storage::open(storage::StorageConfig {
        db_path: w.dir.path().join("evorch.db"),
        ..Default::default()
    })
    .unwrap();
    assert!(
        other
            .handle()
            .cancel_pr_notice_if_current(old.clone())
            .unwrap()
    );
    let manual = p
        .service
        .request_manual_notice("t", 1, &"a".repeat(40))
        .await
        .unwrap();
    assert_eq!(manual.notice_id, old.notice_id);
    assert!(manual.reservation_revision > old.reservation_revision);
    logs.release.notify_one();
    // This explicit arrival distinguishes fresh preparation from a stale result
    // incorrectly making the replacement ready.
    logs.arrived.notified().await;
    assert_eq!(notices(&p)[0].phase, PrNoticePhase::Reserved);
    logs.release.notify_one();
    hints.ready.notified().await;
    assert_eq!(notices(&p)[0].phase, PrNoticePhase::Ready);
    assert_eq!(notices(&p)[0].mode, PrNoticeMode::Manual);
    assert_eq!(logs.fake.requests().len(), 2);
}

impl Default for DeliveryHints {
    fn default() -> Self {
        Self {
            resumes: tokio::sync::watch::channel(0).0,
            scheduled: Default::default(),
            storage: Default::default(),
            ready: Notify::new(),
        }
    }
}

impl super::super::PrNoticeDelivery for DeliveryHints {
    fn schedule(&self, thread: &str) {
        let storage = self.storage.lock().unwrap();
        assert!(
            storage
                .as_ref()
                .unwrap()
                .pr_notices(key(1), String::new())
                .unwrap()
                .iter()
                .any(|n| n.phase == PrNoticePhase::Ready)
        );
        self.scheduled.lock().unwrap().push(thread.into());
        self.ready.notify_one();
    }
    fn subscribe_resumes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.resumes.subscribe()
    }
}
#[tokio::test(start_paused = true)]
async fn explicit_resume_hint_rescans_links_and_ready_commit_kicks_the_destination_once() {
    let w = World::new();
    let hints = Arc::new(DeliveryHints::default());
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_delivery(enabled(), logs.clone(), hints.clone());
    *hints.storage.lock().unwrap() = Some(p.storage_handle.clone());
    p.link_directly("t", 1);
    let t = target(&p);
    let seq = snapshot(&p, 'a', false);
    attribute(&p, &t, seq, 'a');
    let owner = LaneDeliveryOwner {
        root_run_id: "root".into(),
        generation: 1,
    };
    let epoch = p
        .storage_handle
        .bind_lane_delivery_destination("t".into(), 0, owner.clone(), LaneDestinationAction::Stop)
        .unwrap();
    enable(&p, &t).await;
    settle().await;
    assert!(notices(&p).is_empty());
    // A hint alone cannot confer Resume authority.
    hints.resumes.send_modify(|version| *version += 1);
    settle().await;
    assert!(notices(&p).is_empty());
    assert!(logs.requests().is_empty());
    p.storage_handle
        .bind_lane_delivery_destination(
            "t".into(),
            epoch,
            owner,
            LaneDestinationAction::ExplicitUserResume,
        )
        .unwrap();
    hints.resumes.send_modify(|version| *version += 1);
    hints.ready.notified().await;
    assert_eq!(*hints.scheduled.lock().unwrap(), ["t"]);
    assert_eq!(logs.requests().len(), 1);
    hints.resumes.send_modify(|version| *version += 1);
    settle().await;
    assert_eq!(hints.scheduled.lock().unwrap().len(), 1);
}

// Given: a thread whose head the coordinator attributed to the agent, then a new head it did
// not / Then: the read-only classification says Agent for the first and Unknown for the second,
// and a process that does not own the thread, or a thread without a link, can only say Unknown
#[tokio::test(start_paused = true)]
async fn the_head_attribution_a_display_reads_is_the_one_eligibility_uses() {
    let w = World::new();
    let p = w.process_with_logs(enabled(), Arc::new(FakePullRequestLogSource::new()));
    p.link_directly("t", 1);
    let t = target(&p);
    assert_eq!(
        head_attribution(&p.service, "t"),
        HeadAttribution::Unknown,
        "no snapshot yet"
    );

    let seq = snapshot(&p, 'a', false);
    assert_eq!(
        head_attribution(&p.service, "t"),
        HeadAttribution::Unknown,
        "no publishing seen"
    );
    attribute(&p, &t, seq, 'a');
    assert_eq!(head_attribution(&p.service, "t"), HeadAttribution::Agent);

    snapshot(&p, 'b', false);
    assert_eq!(
        head_attribution(&p.service, "t"),
        HeadAttribution::Unknown,
        "a new head is not the old head's classification"
    );

    let viewer = w.process_with_logs(enabled(), Arc::new(FakePullRequestLogSource::new()));
    assert_eq!(
        head_attribution(&viewer.service, "t"),
        HeadAttribution::Unknown
    );
    assert_eq!(
        head_attribution(&p.service, "unlinked"),
        HeadAttribution::Unknown
    );
}

fn exhaust_budget(w: &World) {
    let sql = rusqlite::Connection::open(w.dir.path().join("evorch.db")).unwrap();
    sql.execute("UPDATE pr_auto_fix_state SET used=3,enabled=0", [])
        .unwrap();
}
fn confirmation_required(error: &PullRequestError) -> bool {
    matches!(
        error,
        PullRequestError::Storage(StorageError::PrAutoFix(
            PrAutoFixRejection::DestinationConfirmationRequired
        ))
    )
}
// Given: the limit stopped auto fix in thread t / When: thread u resets the count / Then: without
// the confirmed previous destination, or with another one, nothing changes; with t named and the
// revisions it saw, the count starts again and u becomes the destination
#[tokio::test(start_paused = true)]
async fn a_reset_from_another_thread_moves_the_destination_only_when_it_names_the_previous_one() {
    let w = World::new();
    let p = w.process(enabled());
    p.link_directly("t", 1);
    let t = target(&p);
    snapshot(&p, 'a', false);
    enable(&p, &t).await;
    p.link_directly("u", 1);
    exhaust_budget(&w);
    let before = p.storage_handle.pr_auto_fix_state(key(1)).unwrap();
    assert!(!before.enabled && before.used == 3);

    let unconfirmed = p
        .service
        .reset_auto_fix_budget("u", 1, before.policy_revision, None)
        .await
        .unwrap_err();
    assert!(confirmation_required(&unconfirmed), "{unconfirmed:?}");
    let wrong = p
        .service
        .reset_auto_fix_budget("u", 1, before.policy_revision, Some("v".into()))
        .await
        .unwrap_err();
    assert!(confirmation_required(&wrong), "{wrong:?}");
    let stale_link = p
        .service
        .reset_auto_fix_budget("u", 2, before.policy_revision, Some("t".into()))
        .await
        .unwrap_err();
    assert!(
        matches!(stale_link, PullRequestError::StaleRevision),
        "{stale_link:?}"
    );
    let stale_policy = p
        .service
        .reset_auto_fix_budget("u", 1, before.policy_revision + 1, Some("t".into()))
        .await
        .unwrap_err();
    assert!(
        matches!(stale_policy, PullRequestError::StaleRevision),
        "{stale_policy:?}"
    );
    assert_eq!(
        p.storage_handle.pr_auto_fix_state(key(1)).unwrap(),
        before,
        "every refusal left the state as it was"
    );

    let after = p
        .service
        .reset_auto_fix_budget("u", 1, before.policy_revision, Some("t".into()))
        .await
        .unwrap();
    assert!(after.enabled && after.used == 0);
    assert_eq!(after.destination_thread_id.as_deref(), Some("u"));
    assert_eq!(after.budget_epoch, before.budget_epoch + 1);
}
// Given: thread u already is the destination / When: it resets the count with a confirmation that
// names another thread (the screen was stale) / Then: the reset is refused
#[tokio::test(start_paused = true)]
async fn a_reset_naming_a_destination_that_has_since_moved_here_is_refused() {
    let w = World::new();
    let p = w.process(enabled());
    p.link_directly("t", 1);
    let t = target(&p);
    snapshot(&p, 'a', false);
    enable(&p, &t).await;
    p.link_directly("u", 1);
    let s = p.storage_handle.pr_auto_fix_state(key(1)).unwrap();
    p.service
        .change_auto_fix_destination("u", 1, s.policy_revision, Some("t".into()))
        .await
        .unwrap();
    exhaust_budget(&w);
    let s = p.storage_handle.pr_auto_fix_state(key(1)).unwrap();
    let error = p
        .service
        .reset_auto_fix_budget("u", 1, s.policy_revision, Some("t".into()))
        .await
        .unwrap_err();
    assert!(confirmation_required(&error), "{error:?}");
    p.service
        .reset_auto_fix_budget("u", 1, s.policy_revision, None)
        .await
        .unwrap();
}
// Given: threads t and u have active links and v has none / When: the global auto fix switch is
// turned off, an update changes nothing about it, and it is turned on / Then: t and u are each
// told to read again, once per change, and v and a no-change update announce nothing
#[tokio::test(start_paused = true)]
async fn the_global_auto_fix_switch_announces_each_linked_thread_only_when_it_changes() {
    let w = World::new();
    let mut p = w.process(enabled());
    p.link_directly("t", 1);
    p.link_directly("u", 2);
    let announced = |events: &[PullRequestEvent]| {
        let mut threads: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                PullRequestEvent::AutoFixChanged {
                    thread_id,
                    link_revision,
                    transition_seq,
                    reason: PullRequestAutoFixChange::Settings,
                    ..
                } => Some((thread_id.clone(), *link_revision, *transition_seq)),
                _ => None,
            })
            .collect();
        threads.sort();
        threads
    };
    let expected = |p: &Process| {
        ["t", "u"]
            .map(|thread| {
                let state = p.state(thread);
                (
                    thread.to_owned(),
                    state.primary().cloned().unwrap().link_revision,
                    state.transition_seq,
                )
            })
            .to_vec()
    };
    p.quiet_events().await;

    let mut off = enabled();
    off.auto_fix_enabled = false;
    p.service.update_settings(off).unwrap();
    let events = p.quiet_events().await;
    assert_eq!(announced(&events), expected(&p), "{events:?}");

    off.pending_poll_seconds += 1;
    p.service.update_settings(off).unwrap();
    assert!(announced(&p.quiet_events().await).is_empty());

    p.service.update_settings(enabled()).unwrap();
    let events = p.quiet_events().await;
    assert_eq!(announced(&events), expected(&p), "{events:?}");
}

fn announced_threads(events: &[PullRequestEvent]) -> Vec<String> {
    let mut threads: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            PullRequestEvent::AutoFixChanged {
                thread_id,
                reason: PullRequestAutoFixChange::Settings,
                ..
            } => Some(thread_id.clone()),
            _ => None,
        })
        .collect();
    threads.sort();
    threads
}
// Given: the switch is changed before the scheduler has run at all / Then: the change is still
// announced, once the scheduler runs
#[tokio::test(start_paused = true)]
async fn a_switch_change_made_before_the_scheduler_first_runs_is_announced() {
    let w = World::new();
    let mut p = w.process(enabled());
    p.link_directly("t", 1);
    let mut off = enabled();
    off.auto_fix_enabled = false;
    p.service.update_settings(off).unwrap();
    let events = p.quiet_events().await;
    assert_eq!(announced_threads(&events), ["t"], "{events:?}");
}
// Given: the switch is turned off and on again before the scheduler looks / Then: the change is
// not lost although the value is back where it was: each linked thread is told once
#[tokio::test(start_paused = true)]
async fn a_switch_turned_off_and_on_again_between_two_looks_is_announced_once() {
    let w = World::new();
    let mut p = w.process(enabled());
    p.link_directly("t", 1);
    p.link_directly("u", 2);
    p.quiet_events().await;
    let mut off = enabled();
    off.auto_fix_enabled = false;
    p.service.update_settings(off).unwrap();
    p.service.update_settings(enabled()).unwrap();
    let events = p.quiet_events().await;
    assert_eq!(announced_threads(&events), ["t", "u"], "{events:?}");
}

fn stop_at_limit(w: &World, destination: &str) {
    let sql = rusqlite::Connection::open(w.dir.path().join("evorch.db")).unwrap();
    sql.execute(
        "UPDATE pr_auto_fix_state SET enabled=0, used=3, stop_reason='limit_reached', \
         limit_reached_epoch=budget_epoch, destination_thread_id=?1, link_revision=1",
        [destination],
    )
    .unwrap();
    sql.execute_batch(
        "INSERT INTO pr_auto_fix_limit_events(pr_key,budget_epoch,notice_id,at_ns) \
         SELECT pr_key,budget_epoch,'third',1 FROM pr_auto_fix_state;",
    )
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_limit_stop_is_claimed_once_however_many_callers_ask() {
    let w = World::new();
    let p = w.process(enabled());
    p.link_directly("t", 1);
    let t = target(&p);
    enable(&p, &t).await;
    assert_eq!(
        take_limit(&p.service, "t"),
        None,
        "no stop, nothing to tell"
    );
    stop_at_limit(&w, "t");

    let callers = 8;
    let barrier = Arc::new(std::sync::Barrier::new(callers));
    let handles: Vec<_> = (0..callers)
        .map(|_| {
            let (service, barrier) = (p.service.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                take_limit(&service, "t")
            })
        })
        .collect();
    let claimed: Vec<_> = handles
        .into_iter()
        .filter_map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(
        claimed.len(),
        1,
        "exactly one caller takes the notification"
    );
    assert_eq!(claimed[0].key, key(1));
    assert_eq!(claimed[0].link_revision, 1);
    assert_eq!(take_limit(&p.service, "t"), None, "the stop is told once");
}

#[tokio::test(start_paused = true)]
async fn a_limit_stop_is_not_told_in_a_thread_that_is_not_the_destination() {
    let w = World::new();
    let p = w.process(enabled());
    p.link_directly("t", 1);
    let t = target(&p);
    enable(&p, &t).await;
    stop_at_limit(&w, "other");
    assert_eq!(take_limit(&p.service, "t"), None);
}

/// The classification of the thread's primary link for the head the stored snapshot shows, as a
/// display asks for it.
fn head_attribution(service: &PullRequestService, thread: &str) -> HeadAttribution {
    let storage = &service.inner.storage;
    let Some(link) = storage
        .pull_request_thread_state(thread)
        .unwrap()
        .primary()
        .cloned()
    else {
        return HeadAttribution::Unknown;
    };
    let Some(snapshot) = storage.pull_request_snapshot(&link.key).unwrap() else {
        return HeadAttribution::Unknown;
    };
    let Some(facts) = snapshot.facts else {
        return HeadAttribution::Unknown;
    };
    service.head_attribution_at(
        thread,
        link.link_revision,
        snapshot.success_seq,
        &facts.head_sha,
    )
}

/// The one limit notice a caller takes for the thread, if any.
fn take_limit(service: &PullRequestService, thread: &str) -> Option<LimitNotice> {
    let (notices, skipped) = service.take_limit_notifications(thread).unwrap();
    assert_eq!(skipped, 0);
    assert!(notices.len() <= 1);
    notices.into_iter().next()
}

fn snapshot_of(p: &Process, number: u64, head: char) -> u64 {
    let seq = p
        .storage_handle
        .begin_pull_request_fetch(&key(number))
        .unwrap();
    let mut f = facts(PullRequestState::Open, failing());
    f.head_sha = head.to_string().repeat(40);
    for c in &mut f.checks {
        c.head_sha = f.head_sha.clone();
    }
    p.storage_handle
        .commit_pull_request_fetch(&key(number), seq, f, seq as i64)
        .unwrap();
    let mut k = KeyState::new(Instant::now(), false, seq);
    k.next_due = None;
    p.service.inner().lock().keys.insert(key(number), k);
    seq
}

fn target_of(p: &Process, number: u64) -> Target {
    let link = p
        .state("t")
        .active_links
        .iter()
        .find(|link| link.key == key(number))
        .cloned()
        .unwrap();
    Target {
        thread_id: "t".into(),
        key: link.key,
        link_id: link.link_id,
        link_revision: link.link_revision,
    }
}

async fn enable_link(p: &Process, number: u64) {
    let target = target_of(p, number);
    let policy = p.storage_handle.pr_auto_fix_state(key(number)).unwrap();
    p.service
        .set_auto_fix("t", target.link_revision, policy.policy_revision, true)
        .await
        .unwrap();
}

// Given: a thread with link A whose head the agent published (the signal was consumed by A)
// When: a second link B is made and takes its first head with a matching checkout, with no new
// publishing signal, and auto fix is on for B
// Then: the head of B is not the agent's: no automatic notice is made, but a manual one is
#[tokio::test(start_paused = true)]
async fn a_second_link_cannot_use_the_signal_the_first_one_consumed() {
    let w = World::new();
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_logs(enabled(), logs.clone());
    p.link_directly("t", 1);
    p.link_directly("t", 2);
    let a = snapshot_of(&p, 1, 'a');
    {
        let mut state = p.service.inner().lock();
        state.attribution.linked("t", 1);
        state.attribution.succeeded("t");
        state
            .attribution
            .adopt("t", 1, a, &"a".repeat(40), Some(&"a".repeat(40)));
        state.attribution.linked("t", 2);
    }
    let b = snapshot_of(&p, 2, 'b');
    p.service
        .inner()
        .lock()
        .attribution
        .adopt("t", 2, b, &"b".repeat(40), Some(&"b".repeat(40)));
    enable_link(&p, 2).await;
    p.service.inner().coordinate(&[target_of(&p, 2)]).await;
    settle().await;
    assert!(
        p.storage_handle
            .pr_notices(key(2), String::new())
            .unwrap()
            .is_empty()
    );
    assert!(logs.requests().is_empty());
    let manual = p
        .service
        .request_manual_notice("t", target_of(&p, 2).link_revision, &"b".repeat(40))
        .await
        .unwrap();
    assert_eq!(manual.mode, PrNoticeMode::Manual);
    assert_eq!(head_attribution(&p.service, "t"), HeadAttribution::Unknown);
}

// Given: a publishing signal nobody consumed before B is linked
// Then: B's first head can be the agent's, and an automatic notice is made for B, while A's
// notices and policy are untouched
#[tokio::test(start_paused = true)]
async fn a_signal_before_the_second_link_is_usable_by_it() {
    let w = World::new();
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_logs(enabled(), logs.clone());
    p.link_directly("t", 1);
    p.link_directly("t", 2);
    let a = snapshot_of(&p, 1, 'a');
    {
        let mut state = p.service.inner().lock();
        state.attribution.linked("t", 1);
        state.attribution.succeeded("t");
        state
            .attribution
            .adopt("t", 1, a, &"a".repeat(40), Some(&"a".repeat(40)));
        state.attribution.succeeded("t");
        state.attribution.linked("t", 2);
    }
    let b = snapshot_of(&p, 2, 'b');
    p.service
        .inner()
        .lock()
        .attribution
        .adopt("t", 2, b, &"b".repeat(40), Some(&"b".repeat(40)));
    enable_link(&p, 2).await;
    p.service.inner().coordinate(&[target_of(&p, 2)]).await;
    settle().await;
    let made = p.storage_handle.pr_notices(key(2), String::new()).unwrap();
    assert_eq!(made.len(), 1);
    assert_eq!(made[0].mode, PrNoticeMode::Auto);
    assert!(
        p.storage_handle
            .pr_notices(key(1), String::new())
            .unwrap()
            .is_empty()
    );
}

// Given: two links whose notices and policy are ready
// When: one link is unlinked
// Then: the notice of that pull request is cancelled, while the other link's notice, policy and
// delivery stay
#[tokio::test(start_paused = true)]
async fn unlinking_one_link_leaves_the_notice_and_policy_of_the_other() {
    let w = World::new();
    let logs = Arc::new(FakePullRequestLogSource::new());
    let p = w.process_with_logs(enabled(), logs.clone());
    p.link_directly("t", 1);
    p.link_directly("t", 2);
    for (number, head) in [(1, 'a'), (2, 'b')] {
        let seq = snapshot_of(&p, number, head);
        let h = head.to_string().repeat(40);
        let mut state = p.service.inner().lock();
        state.attribution.succeeded("t");
        state
            .attribution
            .adopt("t", target_of_revision(&p, number), seq, &h, Some(&h));
    }
    enable_link(&p, 1).await;
    enable_link(&p, 2).await;
    for number in [1, 2] {
        p.service.inner().coordinate(&[target_of(&p, number)]).await;
    }
    settle().await;
    for number in [1, 2] {
        let made = p
            .storage_handle
            .pr_notices(key(number), String::new())
            .unwrap();
        assert_eq!(made.len(), 1, "pull request {number}");
        assert_eq!(made[0].phase, PrNoticePhase::Ready);
    }
    let revision = p.state("t").lifecycle_revision;
    p.service
        .unlink("t", revision, Some(target_of(&p, 2).link_revision))
        .await
        .unwrap();
    let first = p.storage_handle.pr_notices(key(1), String::new()).unwrap();
    let second = p.storage_handle.pr_notices(key(2), String::new()).unwrap();
    assert_eq!(first[0].phase, PrNoticePhase::Ready);
    assert_eq!(second[0].phase, PrNoticePhase::Cancelled);
    assert!(p.storage_handle.pr_auto_fix_state(key(1)).unwrap().enabled);
    assert!(!p.storage_handle.pr_auto_fix_state(key(2)).unwrap().enabled);
}

fn target_of_revision(p: &Process, number: u64) -> u64 {
    target_of(p, number).link_revision
}

// Given: a limit stop of each of two links
// Then: each is told once; a link whose state cannot be decoded is skipped and counted, and the
// other link is still told
#[tokio::test(start_paused = true)]
async fn the_limit_notices_of_the_links_are_told_one_by_one() {
    let w = World::new();
    let p = w.process(enabled());
    p.link_directly("t", 1);
    p.link_directly("t", 2);
    enable_link(&p, 1).await;
    enable_link(&p, 2).await;
    let sql = rusqlite::Connection::open(w.dir.path().join("evorch.db")).unwrap();
    sql.execute_batch(
        "UPDATE pr_auto_fix_state SET stop_reason='limit_reached', limit_reached_epoch=budget_epoch, used=3, enabled=0;
         INSERT INTO pr_auto_fix_limit_events(pr_key,budget_epoch,notice_id,at_ns) SELECT pr_key,budget_epoch,'third',1 FROM pr_auto_fix_state;",
    )
    .unwrap();
    let (notices, skipped) = p.service.take_limit_notifications("t").unwrap();
    let mut numbers: Vec<_> = notices.iter().map(|n| n.key.number).collect();
    numbers.sort_unstable();
    assert_eq!((numbers, skipped), (vec![1, 2], 0));
    let (again, _) = p.service.take_limit_notifications("t").unwrap();
    assert!(again.is_empty(), "each stop is told once");

    // A link whose state cannot be decoded is skipped and counted; the other is still told.
    sql.execute_batch(
        "UPDATE pr_auto_fix_state SET budget_epoch = 'x' WHERE pr_key = json_array('github','github.com','turtton/evorch',2);
         UPDATE pr_auto_fix_limit_events SET notified_at_ns = NULL WHERE pr_key = json_array('github','github.com','turtton/evorch',1);",
    )
    .unwrap();
    let (notices, skipped) = p.service.take_limit_notifications("t").unwrap();
    assert_eq!(skipped, 1);
    assert!(notices.len() <= 1);
}
