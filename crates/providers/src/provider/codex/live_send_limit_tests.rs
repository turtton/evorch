//! The single-use slots, and what `send` does at its boundary. Nothing leaves the machine: the
//! servers are loopback listeners that the test waits on for what they receive, never for time.

use futures_util::FutureExt;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::message::{AttemptLog, ObservationContext};

fn key(case: &str, profile: &str, trial: u64) -> CallKey {
    CallKey {
        case: case.into(),
        profile: profile.into(),
        trial,
    }
}

/// The 12 calls of the review check: 3 cases, 2 profiles, 2 trials.
fn plan() -> Vec<CallKey> {
    let mut keys = Vec::new();
    for case in ["match", "mismatch", "no-verification"] {
        for profile in ["personal", "work"] {
            for trial in 1..=2 {
                keys.push(key(case, profile, trial));
            }
        }
    }
    keys
}

fn observer() -> (AttemptObserver, AttemptLog) {
    let log = AttemptLog::default();
    let observation = ObservationContext {
        attempts: Some(log.clone()),
        ..ObservationContext::default()
    };
    (
        AttemptObserver::new(
            None,
            "openai-codex",
            Some("personal".into()),
            "openai-codex-responses",
            "model",
            true,
            Some(observation),
        ),
        log,
    )
}

fn request(url: &str) -> reqwest::Request {
    reqwest::Client::new().post(url).body("{}").build().unwrap()
}

// Given: a plan of 12 calls / When: calls are started in every wrong way / Then: each is refused
// and nothing is spent by a refusal to start
#[test]
fn a_call_starts_only_once_and_only_when_planned_and_free() {
    let limit = LiveSendLimit::new(plan()).unwrap();
    let first = key("match", "personal", 1);
    assert_eq!(
        limit.begin(&key("other", "personal", 1)),
        Err(BeginError::Unplanned)
    );
    limit.begin(&first).unwrap();
    assert_eq!(limit.begin(&first), Err(BeginError::Busy));
    assert_eq!(
        limit.begin(&key("match", "personal", 2)),
        Err(BeginError::Busy),
        "one call at a time"
    );
    assert!(limit.end().is_empty());
    assert_eq!(limit.begin(&first), Err(BeginError::AlreadyStarted));
    assert!(!limit.halted());
    limit.begin(&key("match", "personal", 2)).unwrap();
    assert!(
        LiveSendLimit::new(vec![first.clone(), first])
            .is_err_and(|duplicate| duplicate.case == "match"),
        "a key that appears twice is a plan error"
    );
}

// Given: a call armed with its one slot / When: it asks to send twice / Then: the first is
// allowed and unknown until a response is seen; the second is blocked and halts everything
#[test]
fn a_slot_is_spent_before_sending_and_is_never_given_back() {
    let limit = LiveSendLimit::new(plan()).unwrap();
    let call = key("match", "personal", 1);
    limit.begin(&call).unwrap();
    assert!(limit.acquire("req-1", "https://x/responses"));
    assert_eq!(
        limit.counts(),
        (0, 1, 0),
        "spent, and not yet known to be sent"
    );
    assert!(!limit.acquire("req-2", "https://x/responses"));
    assert!(limit.halted());
    limit.forwarded("req-1", 200, false);
    let records = limit.end();
    assert_eq!(
        records
            .iter()
            .map(|r| (r.request_id.as_str(), r.outcome))
            .collect::<Vec<_>>(),
        [
            ("req-1", SendOutcome::Forwarded { status: 200 }),
            ("req-2", SendOutcome::Blocked)
        ]
    );
    assert!(
        records
            .iter()
            .all(|record| record.key.as_ref() == Some(&call))
    );
    assert_eq!(
        limit.begin(&key("match", "personal", 2)),
        Err(BeginError::Halted)
    );
    assert_eq!(limit.counts(), (1, 0, 1));
}

// Given: no call armed / When: a request is made / Then: it is blocked and halts
#[test]
fn a_request_with_no_armed_call_is_blocked() {
    let limit = LiveSendLimit::new(plan()).unwrap();
    assert!(!limit.acquire("req-1", "https://x/responses"));
    assert!(limit.halted());
    let records = limit.records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].key.clone(), records[0].outcome),
        (None, SendOutcome::Blocked)
    );
}

// Given: all 12 planned calls used once / When: any is started again, or a new one is /
// Then: every start is refused and the counts are 12 sends
#[test]
fn twelve_calls_use_twelve_slots_and_nothing_is_left() {
    let limit = LiveSendLimit::new(plan()).unwrap();
    for (index, call) in plan().iter().enumerate() {
        limit.begin(call).unwrap();
        assert!(limit.acquire(&format!("req-{index}"), "https://x/responses"));
        limit.forwarded(&format!("req-{index}"), 200, false);
        assert_eq!(limit.end().len(), 1);
    }
    assert_eq!(limit.counts(), (12, 0, 0));
    for call in plan() {
        assert_eq!(limit.begin(&call), Err(BeginError::AlreadyStarted));
    }
    assert_eq!(
        limit.begin(&key("extra", "personal", 1)),
        Err(BeginError::Unplanned)
    );
    assert!(!limit.halted());
}

// Given: a request whose outcome is unknown at `end` / When: the call ends / Then: the
// measurement is halted and the slot stays spent
#[test]
fn an_unknown_outcome_halts_the_measurement_when_the_call_ends() {
    let limit = LiveSendLimit::new(plan()).unwrap();
    limit.begin(&key("match", "personal", 1)).unwrap();
    assert!(limit.acquire("req-1", "https://x/responses"));
    assert!(!limit.halted());
    let records = limit.end();
    assert_eq!(records[0].outcome, SendOutcome::Unknown);
    assert!(limit.halted());
    assert_eq!(
        limit.begin(&key("match", "personal", 2)),
        Err(BeginError::Halted)
    );
}

// Given: a server that answers 307 with a Location to a second server / When: the limited client
// sends / Then: the first is reached once, the second never, the record is a forwarded 307 and
// the measurement halts with a fixed error
#[tokio::test]
async fn a_redirect_is_neither_followed_nor_resent() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_url = format!("http://{}/elsewhere", target.local_addr().unwrap());
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_url = format!("http://{}/responses", origin.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut stream, _) = origin.accept().await.unwrap();
        let mut buffer = vec![0; 4096];
        let _ = stream.read(&mut buffer).await.unwrap();
        stream
            .write_all(
                format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {target_url}\r\nContent-Length: 0\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
    });

    let limit = LiveSendLimit::new(plan()).unwrap();
    let call = key("match", "personal", 1);
    limit.begin(&call).unwrap();
    let (mut observer, log) = observer();
    let error = send(&limit, request(&origin_url), &mut observer)
        .await
        .unwrap_err();
    served.await.unwrap();
    assert!(matches!(&error, ProviderError::Request(text) if text.contains("redirect refused")));
    assert!(limit.halted());
    let records = limit.end();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, SendOutcome::Forwarded { status: 307 });
    assert_eq!(records[0].destination, origin_url);
    assert_eq!(
        log.snapshot()
            .iter()
            .map(|a| a.request_id.clone())
            .collect::<Vec<_>>(),
        [records[0].request_id.clone()]
    );
    // The second server saw nothing: nobody connected to it.
    assert!(target.accept().now_or_never().is_none());
}

// Given: a server that reads the request and closes without answering / When: the limited client
// sends / Then: the outcome stays unknown, the slot is spent and the measurement halts
#[tokio::test]
async fn a_send_that_fails_midway_stays_unknown_and_halts() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/responses", origin.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut stream, _) = origin.accept().await.unwrap();
        let mut buffer = vec![0; 4096];
        let _ = stream.read(&mut buffer).await.unwrap();
    });

    let limit = LiveSendLimit::new(plan()).unwrap();
    limit.begin(&key("match", "personal", 1)).unwrap();
    let (mut observer, _log) = observer();
    let error = send(&limit, request(&url), &mut observer)
        .await
        .unwrap_err();
    served.await.unwrap();
    assert!(matches!(&error, ProviderError::Request(text) if text.contains("outcome unknown")));
    assert!(limit.halted());
    let records = limit.end();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, SendOutcome::Unknown);
}

// Given: a request the server has received but not answered / When: the sending future is
// dropped (a review deadline, a cancelled run) / Then: one unknown record remains, with the id the
// attempt log has, the slot is spent and the next call cannot start
#[tokio::test]
async fn a_send_dropped_after_the_server_saw_it_is_still_counted() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/responses", origin.local_addr().unwrap());
    let (received, notified) = tokio::sync::oneshot::channel();
    let hold = tokio::spawn(async move {
        let (mut stream, _) = origin.accept().await.unwrap();
        let mut buffer = vec![0; 4096];
        let _ = stream.read(&mut buffer).await.unwrap();
        received.send(()).unwrap();
        // Keep the connection open until the client is gone.
        let _ = stream.read(&mut buffer).await;
    });

    let limit = LiveSendLimit::new(plan()).unwrap();
    limit.begin(&key("match", "personal", 1)).unwrap();
    let (mut observer, log) = observer();
    {
        let sending = send(&limit, request(&url), &mut observer);
        tokio::pin!(sending);
        tokio::select! {
            _ = &mut sending => panic!("the server never answers"),
            _ = notified => {}
        }
    }
    drop(observer);
    hold.await.unwrap();
    let records = limit.end();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, SendOutcome::Unknown);
    assert_eq!(
        log.snapshot()
            .iter()
            .map(|a| a.request_id.as_str())
            .collect::<Vec<_>>(),
        [records[0].request_id.as_str()]
    );
    assert!(limit.halted());
    assert_eq!(
        limit.begin(&key("match", "personal", 2)),
        Err(BeginError::Halted)
    );
}

// Given: a normal 200 / When: the limited client sends / Then: the response is returned, the record
// is one forwarded 200 with the attempt-log id and the real destination
#[tokio::test]
async fn an_ordinary_response_is_one_forwarded_record() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/responses", origin.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut stream, _) = origin.accept().await.unwrap();
        let mut buffer = vec![0; 4096];
        let _ = stream.read(&mut buffer).await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
    });
    let limit = LiveSendLimit::new(plan()).unwrap();
    limit.begin(&key("match", "personal", 1)).unwrap();
    let (mut observer, log) = observer();
    let response = send(&limit, request(&url), &mut observer).await.unwrap();
    assert_eq!(response.status(), 200);
    served.await.unwrap();
    let records = limit.end();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, SendOutcome::Forwarded { status: 200 });
    assert_eq!(records[0].destination, url);
    assert_eq!(log.snapshot()[0].request_id, records[0].request_id);
    assert!(!limit.halted());
}

// Given: a request with no armed call / When: it is sent / Then: nothing reaches the server
#[tokio::test]
async fn a_send_with_no_armed_call_never_reaches_the_server() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/responses", origin.local_addr().unwrap());
    let limit = LiveSendLimit::new(plan()).unwrap();
    let (mut observer, log) = observer();
    let error = send(&limit, request(&url), &mut observer)
        .await
        .unwrap_err();
    assert!(matches!(&error, ProviderError::Request(text) if text.contains("send refused")));
    assert!(
        origin.accept().now_or_never().is_none(),
        "nothing connected"
    );
    assert_eq!(limit.counts(), (0, 0, 1));
    assert_eq!(
        log.snapshot().len(),
        1,
        "the refused attempt is closed in the attempt log"
    );
}
