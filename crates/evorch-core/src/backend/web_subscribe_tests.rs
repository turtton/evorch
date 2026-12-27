//! The Web subscribe of `HostBackend`: its snapshot may wait for a model refresh that a command
//! asked for, so it runs on the blocking pool, under the tracked deliveries (#2103).

use super::web_send_tests::{open, run_of, send, web_session};
use super::*;
use crate::blocking::Job;
use std::{future::Future, pin::Pin, task::Poll};
use workbench_protocol::events::{SnapshotItem, SubscriptionScope};

fn thread_scope(thread: &str) -> Subscribe {
    Subscribe {
        scope: SubscriptionScope::Thread {
            thread: ThreadId::new(thread).unwrap(),
        },
        after: None,
    }
}

async fn pending<T>(mut future: Pin<&mut impl Future<Output = T>>) {
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx)))
            .await
            .is_pending()
    );
}

// Given: a model refresh that is held, and a send that was answered meanwhile
// When: the Web subscribes to the new thread, on a runtime that has one thread
// Then: the subscribe waits without that thread, and answers with the new thread once the
//       refresh is let go
#[tokio::test]
async fn a_web_subscribe_waits_for_a_held_refresh_off_the_runtime() {
    let (_dir, mut core) = open(0).await;
    let backend = HostBackend::new(core.host.clone(), "web-subscribe".into());
    let (session, context) = web_session();
    let (entered, release) = backend.projection.hold_next_refresh();
    run_of(
        &backend
            .handle_request(&session, send("new-1", 1), context.clone())
            .await,
    );
    entered.await.unwrap();

    let gate = backend
        .blocking_hooks
        .lock()
        .unwrap()
        .hold(Job::Subscribe, false);
    gate.release.send(()).unwrap();
    let mut subscribe =
        Box::pin(backend.subscribe(session.client_id.clone(), thread_scope("new-1"), context));
    pending(subscribe.as_mut()).await;
    gate.started.await.unwrap();

    let (ping, pong) = tokio::sync::oneshot::channel();
    tokio::spawn(async move { ping.send(()).unwrap() });
    pong.await.unwrap();
    pending(subscribe.as_mut()).await;

    release.send(()).unwrap();
    let subscription = subscribe.await.unwrap();
    let page = subscription.started.initial_page.unwrap();
    assert!(
        page.items
            .iter()
            .any(|item| matches!(item, SnapshotItem::Thread(t) if t.id.as_str() == "new-1"))
    );
    core.shutdown().await.unwrap();
}

// Given: a Web subscribe whose job waits for a held refresh
// When: its caller goes away and the deliveries are drained
// Then: the drain waits for the job, nothing stays subscribed, and no later subscribe starts
#[tokio::test]
async fn a_drain_waits_for_the_subscribe_of_a_caller_that_went_away() {
    let (_dir, mut core) = open(0).await;
    let backend = HostBackend::new(core.host.clone(), "web-subscribe".into());
    let (session, context) = web_session();
    let (entered, release) = backend.projection.hold_next_refresh();
    run_of(
        &backend
            .handle_request(&session, send("new-1", 1), context.clone())
            .await,
    );
    entered.await.unwrap();

    let gate = backend
        .blocking_hooks
        .lock()
        .unwrap()
        .hold(Job::Subscribe, false);
    gate.release.send(()).unwrap();
    let mut subscribe = Box::pin(backend.subscribe(
        session.client_id.clone(),
        thread_scope("new-1"),
        context.clone(),
    ));
    pending(subscribe.as_mut()).await;
    gate.started.await.unwrap();
    drop(subscribe);

    let mut drain = Box::pin(backend.drain_for_restart());
    pending(drain.as_mut()).await;
    release.send(()).unwrap();
    drain.await.unwrap();
    assert_eq!(backend.projection.live_subscribers(), 0);

    let refused = backend
        .subscribe(session.client_id.clone(), thread_scope("new-1"), context)
        .await;
    assert_eq!(refused.err().unwrap().code, ErrorCode::Busy);
    core.shutdown().await.unwrap();
}

// Given: a Web subscribe whose job panics after its caller went away
// When: the deliveries are drained
// Then: the drain is not confirmed
#[tokio::test]
async fn a_subscribe_job_that_panicked_leaves_the_drain_unconfirmed() {
    let (_dir, mut core) = open(0).await;
    let backend = HostBackend::new(core.host.clone(), "web-subscribe".into());
    let (session, context) = web_session();
    let gate = backend
        .blocking_hooks
        .lock()
        .unwrap()
        .hold(Job::Subscribe, true);
    let mut subscribe = Box::pin(backend.subscribe(
        session.client_id.clone(),
        Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        },
        context,
    ));
    pending(subscribe.as_mut()).await;
    gate.started.await.unwrap();
    drop(subscribe);

    gate.release.send(()).unwrap();
    gate.completed.await.unwrap();
    assert!(backend.drain_for_restart().await.is_err());
    assert_eq!(backend.projection.live_subscribers(), 0);
    core.shutdown().await.unwrap();
}

// Given: a Web subscribe to a thread that is not there
// When: it is refused and the deliveries are drained
// Then: the refusal is the caller's answer, and the drain is confirmed
#[tokio::test]
async fn a_refused_subscribe_does_not_fail_the_drain() {
    let (_dir, mut core) = open(0).await;
    let backend = HostBackend::new(core.host.clone(), "web-subscribe".into());
    let (session, context) = web_session();

    let refused = backend
        .subscribe(session.client_id, thread_scope("nowhere"), context)
        .await;

    assert_eq!(refused.err().unwrap().code, ErrorCode::NotFound);
    backend.drain_for_restart().await.unwrap();
    core.shutdown().await.unwrap();
}
