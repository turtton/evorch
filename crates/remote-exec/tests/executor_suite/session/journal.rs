//! A call dispatched with a journal is written only after the journal took it.

use remote_exec::session::{DispatchEntry, DispatchJournal, JournalError, JournalErrorKind};
use tokio::sync::oneshot;

use super::*;

type Answer = Result<(), JournalError>;

/// Reports each entry, then answers what the test sends.
struct TestJournal {
    entries: mpsc::UnboundedSender<DispatchEntry>,
    answer: Mutex<Option<oneshot::Receiver<Answer>>>,
}

#[async_trait]
impl DispatchJournal for TestJournal {
    async fn record(&self, entry: &DispatchEntry) -> Result<(), JournalError> {
        let answer = self.answer.lock().unwrap().take().expect("asked once");
        self.entries.send(entry.clone()).unwrap();
        answer.await.expect("the test answers")
    }
}

fn journal() -> (
    Arc<TestJournal>,
    mpsc::UnboundedReceiver<DispatchEntry>,
    oneshot::Sender<Answer>,
) {
    let (entries, received) = mpsc::unbounded_channel();
    let (answer, awaited) = oneshot::channel();
    let journal = TestJournal {
        entries,
        answer: Mutex::new(Some(awaited)),
    };
    (Arc::new(journal), received, answer)
}

fn frames_of_calls(input: &[CoreFrame]) -> Vec<String> {
    input
        .iter()
        .filter_map(|frame| match frame {
            CoreFrame::Call { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

impl Rig {
    fn recorded_dispatch(&self, call: RemoteCall, journal: Arc<TestJournal>) -> PendingCall {
        self.pool.dispatch_recorded(&self.target(1), call, journal)
    }

    fn key(&self, incarnation: u64) -> SessionKey {
        SessionKey {
            env: self.env.id.clone(),
            incarnation: Incarnation(incarnation),
        }
    }
}

#[tokio::test]
async fn sj1_the_call_is_written_after_the_journal_took_its_entry() {
    let rig = Rig::new().await;
    completed(rig.shell("true").outcome().await);
    let link = rig.switch.link(0).await;
    let (journal, mut entries, answer) = journal();
    let mut request = rig.remote("shell", json!({"command": "echo two"}));
    request.parent_call_id = Some("parent".to_owned());
    let call_id = request.call_id.clone();
    let mut call = rig.recorded_dispatch(request, journal);

    let entry = entries.recv().await.unwrap();
    assert_eq!(
        entry,
        DispatchEntry {
            record_id: call.record_id().to_owned(),
            key: rig.key(1),
            run_id: RUN.to_owned(),
            call_id,
            parent_call_id: Some("parent".to_owned()),
            tool: "shell".to_owned(),
        }
    );
    assert_eq!(frames_of_calls(&link.input()).len(), 1, "only the first");
    assert_eq!(rig.pool.probe().count(ProbeEvent::Sent), 1);
    assert_eq!(starts(&rig.env), 1);

    answer.send(Ok(())).unwrap();
    assert!(completed(call.outcome().await).contains("two"));
    assert_eq!(frames_of_calls(&link.input())[1..], [call.record_id()]);
}

#[tokio::test]
async fn sj2_a_call_the_journal_refuses_is_not_sent() {
    let mut rig = Rig::new().await;
    for (serial, kind) in [
        (1, JournalErrorKind::Failed),
        (2, JournalErrorKind::Duplicate),
    ] {
        let (journal, _entries, answer) = journal();
        let error = JournalError {
            kind,
            detail: "no".to_owned(),
        };
        answer.send(Err(error.clone())).unwrap();
        let mut call = rig.recorded_dispatch(rig.remote("shell", json!({})), journal);
        assert_eq!(
            call.outcome().await,
            RemoteOutcome::NotSent(NotSent::Journal(error))
        );
        rig.drops.wait(serial).await;
    }
    assert_eq!(rig.switch.launches(), 0);
    completed(rig.shell("true").outcome().await);
}

#[tokio::test]
async fn sj3_a_cancel_or_a_close_while_the_journal_writes_sends_nothing() {
    let mut rig = Rig::new().await;
    let (cancelled, mut entries, mut answer) = journal();
    let mut call = rig.recorded_dispatch(rig.remote("shell", json!({})), cancelled);
    entries.recv().await.unwrap();
    call.cancel();
    assert_eq!(
        call.outcome().await,
        RemoteOutcome::NotSent(NotSent::Cancelled)
    );
    // The journal's future is dropped.
    answer.closed().await;
    rig.drops.wait(1).await;

    let (closed, mut entries, mut answer) = journal();
    let mut call = rig.recorded_dispatch(rig.remote("shell", json!({})), closed);
    entries.recv().await.unwrap();
    assert!(rig.close(1).possibly_executed.is_empty());
    assert_eq!(
        call.outcome().await,
        RemoteOutcome::NotSent(NotSent::Closed)
    );
    answer.closed().await;
    rig.drops.wait(2).await;
    assert_eq!(rig.switch.launches(), 0);
}

#[tokio::test]
async fn sj4_a_replacement_after_the_entry_leaves_it_with_the_old_incarnation() {
    let mut rig = Rig::new().await;
    let mut connecting = rig.switch.hold_exec(&["evorch-launch"]);
    let (journal, mut entries, answer) = journal();
    answer.send(Ok(())).unwrap();
    let mut old = rig.recorded_dispatch(rig.remote("shell", json!({})), journal);
    let entry = entries.recv().await.unwrap();
    connecting.arrived(1).await;

    let mut new = rig.dispatch_at(2, "shell", json!({"command": "echo two"}));
    assert_eq!(
        old.outcome().await,
        RemoteOutcome::NotSent(NotSent::Retired)
    );
    assert_eq!(entry.key, rig.key(1));
    rig.drops.wait(1).await;
    drop(connecting);
    completed(new.outcome().await);
    assert_eq!(starts(&rig.env), 1, "only the newer call");
}

#[tokio::test]
async fn sj5_a_call_without_a_call_id_is_refused_before_the_journal() {
    let rig = Rig::new().await;
    let (journal, mut entries, _answer) = journal();
    let mut request = rig.remote("shell", json!({"command": "echo one"}));
    request.call_id = String::new();
    let mut refused = rig.recorded_dispatch(request.clone(), journal);
    assert_eq!(
        refused.outcome().await,
        RemoteOutcome::NotSent(NotSent::InvalidRequest)
    );
    // Its only handle is gone without an entry.
    assert_eq!(entries.recv().await, None);
    assert_eq!(rig.pool.probe().count(ProbeEvent::Admitted), 0);

    // `dispatch` is as it was.
    let mut unrecorded = rig.pool.dispatch(&rig.target(1), request);
    assert!(completed(unrecorded.outcome().await).contains("one"));
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn sj6_the_journal_is_asked_before_the_permit() {
    let rig = Rig::new().await;
    let (mut holding, release) = rig.waiting().await;
    let (journal, mut entries, answer) = journal();
    let mut call = rig.recorded_dispatch(rig.remote("shell", json!({})), journal);
    // The other call still holds the environment.
    entries.recv().await.unwrap();
    assert_eq!(rig.pool.probe().count(ProbeEvent::PermitWaiting), 0);
    answer.send(Ok(())).unwrap();
    rig.reached(ProbeEvent::PermitWaiting, 1).await;
    release.release();
    completed(holding.outcome().await);
    completed(call.outcome().await);
}
