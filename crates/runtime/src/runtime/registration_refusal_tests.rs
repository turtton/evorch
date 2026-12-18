//! An execution the final registration check refuses is never reported as registered. Its
//! refusal is readable from its own admission, and its resources are released for that
//! execution alone (U0a).
use super::*;
use crate::discord_intake::{
    REFUSED,
    tests::{Authority, THREAD, intake_config},
};
use crate::quiesce::StopReason;
use crate::scratch::{ScratchKey, ThreadScratch};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Notify, Semaphore};

const PROMPT: &str = "prompt-refused";

pub(crate) fn injected() -> RuntimeError {
    RuntimeError::Model {
        reason: "injected final-check refusal".into(),
    }
}

#[derive(Clone, Copy)]
enum AdmitOutcome {
    Admit,
    Refuse,
    /// Refuses with the very words of the intake check.
    RefuseAsTheIntakeCheck,
    Panic,
}

/// Counts calls and gates provider admission; its turns never finish.
struct RefusalModel {
    admission: bool,
    admit_entered: Notify,
    admit_release: Semaphore,
    admit_outcome: Mutex<AdmitOutcome>,
    complete_calls: AtomicUsize,
    complete_entered: Notify,
    inputs: Mutex<Vec<String>>,
}

impl RefusalModel {
    fn new(admission: bool) -> Arc<Self> {
        Arc::new(Self {
            admission,
            admit_entered: Notify::new(),
            admit_release: Semaphore::new(0),
            admit_outcome: Mutex::new(AdmitOutcome::Admit),
            complete_calls: AtomicUsize::new(0),
            complete_entered: Notify::new(),
            inputs: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl crate::AgentModel for RefusalModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "refusal-test".into()
    }

    fn requires_admission(&self) -> bool {
        self.admission
    }

    async fn admit(&self, _: &crate::AgentInvocationContext, _: Role) -> Result<(), RuntimeError> {
        self.admit_entered.notify_one();
        self.admit_release.acquire().await.unwrap().forget();
        let outcome = *self.admit_outcome.lock().unwrap();
        match outcome {
            AdmitOutcome::Admit => Ok(()),
            AdmitOutcome::Refuse => Err(RuntimeError::Model {
                reason: "provider refused admission".into(),
            }),
            AdmitOutcome::RefuseAsTheIntakeCheck => Err(RuntimeError::Model {
                reason: REFUSED.into(),
            }),
            AdmitOutcome::Panic => panic!("provider admission exploded"),
        }
    }

    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.complete_calls.fetch_add(1, Ordering::SeqCst);
        *self.inputs.lock().unwrap() = messages
            .iter()
            .filter(|message| message.role == providers::Role::User)
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                providers::ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        self.complete_entered.notify_one();
        std::future::pending().await
    }
}

/// What the final-check hook saw. `sole_user` is whether this execution was the only
/// registered scratch user of the thread when the check ran.
#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    runs: Mutex<Vec<RunId>>,
    sole_user: AtomicBool,
}

/// Observe that the checked execution alone holds the thread's scratch, then register another
/// generation of the same run, before the checked execution's failure is settled.
fn register_other_generation(scratch: &ThreadScratch, run: RunId) -> bool {
    let sole = scratch.archive_snapshot(THREAD).is_none();
    scratch
        .register_execution(&ScratchKey::Thread(THREAD.into()), run, "Y")
        .unwrap();
    sole
}

pub(crate) fn runtime_over(
    config: &storage::StorageConfig,
    storage: &storage::Storage,
    model: Arc<dyn crate::AgentModel>,
) -> (AgentRuntime, event_bus::EventReceiver) {
    let bus = Arc::new(event_bus::EventBus::new(256));
    let events = bus.subscribe();
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model)
        .with_run_store(crate::RunStore::open(config, storage.handle()).unwrap());
    (runtime, events)
}

struct World {
    _dir: Arc<tempfile::TempDir>,
    config: storage::StorageConfig,
    storage: Arc<storage::Storage>,
    model: Arc<RefusalModel>,
    runtime: AgentRuntime,
    authority: Arc<Authority>,
    scratch: Arc<ThreadScratch>,
    events: event_bus::EventReceiver,
    probe: Arc<Probe>,
}

impl World {
    /// A runtime over a real store whose scratch use is registered per execution when
    /// `sandbox` is set.
    fn new(admission: bool, sandbox: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("refusal.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let model = RefusalModel::new(admission);
        let (mut runtime, events) = runtime_over(&config, &storage, model.clone());
        if sandbox {
            runtime = runtime.with_sandbox_root(dir.path().join("sandbox"));
        }
        let scratch = Arc::new(ThreadScratch::at(dir.path().join("scratch")));
        runtime.set_thread_scratch(scratch.clone());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        runtime.declare_discord_intake(authority.clone());
        Self {
            _dir: Arc::new(dir),
            config,
            storage: Arc::new(storage),
            model,
            runtime,
            authority,
            scratch,
            events,
            probe: Arc::default(),
        }
    }

    /// A new process over the same store, with a model of its own.
    fn reopen(&self) -> Self {
        let model = RefusalModel::new(false);
        let (runtime, events) = runtime_over(&self.config, &self.storage, model.clone());
        Self {
            _dir: self._dir.clone(),
            config: self.config.clone(),
            storage: self.storage.clone(),
            model,
            runtime,
            authority: self.authority.clone(),
            scratch: self.scratch.clone(),
            events,
            probe: Arc::default(),
        }
    }

    /// The final check refuses because the host stopped vouching for the intake after the
    /// earlier checks passed; the real check does the refusing.
    fn refuse_through_authority(&self, other_generation: bool) {
        let probe = self.probe.clone();
        let authority = self.authority.clone();
        let scratch = self.scratch.clone();
        self.runtime
            .set_registration_check_hook_for_test(Some(Arc::new(move |run: RunId| {
                probe.calls.fetch_add(1, Ordering::SeqCst);
                probe.runs.lock().unwrap().push(run);
                if other_generation {
                    probe
                        .sole_user
                        .store(register_other_generation(&scratch, run), Ordering::SeqCst);
                }
                authority.0.store(false, Ordering::SeqCst);
                None
            })));
    }

    fn refuse_by_injection(&self, other_generation: bool) {
        let probe = self.probe.clone();
        let scratch = self.scratch.clone();
        self.runtime
            .set_registration_check_hook_for_test(Some(Arc::new(move |run: RunId| {
                probe.calls.fetch_add(1, Ordering::SeqCst);
                probe.runs.lock().unwrap().push(run);
                if other_generation {
                    probe
                        .sole_user
                        .store(register_other_generation(&scratch, run), Ordering::SeqCst);
                }
                Some(injected())
            })));
    }

    fn incarnation(&self, run: RunId) -> String {
        self.runtime
            .execution_snapshot(run)
            .unwrap()
            .publication()
            .incarnation()
    }

    /// The hook ran once, for `run`, and saw the checked execution as the thread's only user.
    fn assert_checked_once(&self, run: RunId) {
        assert_eq!(self.probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(*self.probe.runs.lock().unwrap(), vec![run]);
        assert!(self.probe.sole_user.load(Ordering::SeqCst));
    }

    /// The refused execution is not registered and never reached the provider.
    fn assert_unregistered(&self) {
        assert!(self.runtime.list_agents().is_empty());
        assert_eq!(self.model.complete_calls.load(Ordering::SeqCst), 0);
    }

    /// The durable intent of the refused execution is retired with the terminal reason.
    fn assert_intent_retired(&self, run: RunId, incarnation: &str) {
        assert!(!self.runtime.shared.quiesce.active(run));
        assert!(
            !self
                .runtime
                .shared
                .quiesce
                .has_pending_active_retirement(run, incarnation)
        );
        let intent = self
            .runtime
            .resume_intents()
            .unwrap()
            .into_iter()
            .find(|intent| intent.run_id == run)
            .unwrap();
        assert!(!intent.active);
        assert!(matches!(intent.stop_reason, Some(StopReason::Terminal)));
    }

    fn receipt_status(&self, prompt: &str) -> storage::HostInputStatus {
        self.runtime
            .host_input_receipts(&[prompt.to_string()])
            .unwrap()
            .pop()
            .unwrap()
            .status
    }

    fn receipt_reason(&self, prompt: &str) -> Option<String> {
        self.runtime
            .host_input_receipts(&[prompt.to_string()])
            .unwrap()
            .pop()
            .unwrap()
            .reason
    }

    /// `prompt` was dropped for `reason`, in the receipt and in the notice.
    fn assert_host_input_dropped(&mut self, prompt: &str, reason: &str) {
        assert_eq!(
            self.receipt_status(prompt),
            storage::HostInputStatus::Dropped
        );
        assert_eq!(self.receipt_reason(prompt).as_deref(), Some(reason));
        assert!(
            self.events
                .drain_pending_snapshot()
                .into_iter()
                .any(|event| matches!(
                    event.kind,
                    event_bus::EventKind::Lifecycle(
                        LifecycleEvent::HostInputDropped { prompt_id, reason: notified, .. }
                    ) if prompt_id == prompt && notified.as_deref() == Some(reason)
                )),
            "no HostInputDropped notice for {prompt}"
        );
    }

    /// Only the refused execution's scratch use ended: another generation of the run stays
    /// protected until it is released itself.
    fn assert_other_generation_still_protected(&self, run: RunId) {
        assert!(self.scratch.archive_snapshot(THREAD).is_none());
        self.scratch.release_execution(run, "Y");
        assert!(self.scratch.archive_snapshot(THREAD).is_some());
    }
}

fn intake_chat() -> RunConfig {
    RunConfig {
        initial_prompt_id: Some(PROMPT.into()),
        ..intake_config()
    }
}

#[tokio::test]
async fn a_synchronous_final_refusal_is_a_settled_failure_of_its_own_admission() {
    let mut w = World::new(false, true);
    assert!(w.scratch.archive_snapshot(THREAD).is_some());
    w.refuse_through_authority(true);
    let run = w
        .runtime
        .delegate_chat(THREAD, Role::Orchestrator, "intake".into(), intake_chat())
        .unwrap();
    let incarnation = w.incarnation(run);
    let refused = RuntimeError::Model {
        reason: REFUSED.into(),
    };
    assert_eq!(w.runtime.wait(run).await.unwrap_err(), refused);
    assert_eq!(w.runtime.admission_failure(run), Some(refused.clone()));
    assert_eq!(
        w.runtime
            .wait_admission_of(run, &incarnation)
            .await
            .unwrap_err(),
        refused
    );
    w.assert_checked_once(run);
    w.assert_unregistered();
    w.assert_intent_retired(run, &incarnation);
    w.assert_host_input_dropped(PROMPT, storage::INTAKE_UNVERIFIED);
    w.assert_other_generation_still_protected(run);
}

#[tokio::test]
async fn a_reserved_synchronous_final_refusal_completes_the_reserved_admission() {
    let w = World::new(false, true);
    let run = w.runtime.reserve_run_id();
    w.runtime.bind_thread_root(THREAD, run).unwrap();
    w.runtime.reserve_admission(run, None);
    let completion = w
        .runtime
        .shared
        .admissions
        .lock()
        .unwrap()
        .get(&run)
        .unwrap()
        .result
        .clone();
    assert!(completion.borrow().is_none());
    w.refuse_through_authority(true);
    let admission = w
        .runtime
        .try_spawn_run_with_handoff(
            run,
            None,
            Role::Orchestrator,
            "intake".into(),
            intake_config(),
            RunContinuation::FreshThread(THREAD.into()),
            None,
        )
        .expect("a refused registration is still an accepted reservation");
    assert_eq!(admission.run, run);
    let incarnation = admission.execution.publication().incarnation();
    let refused = RuntimeError::Model {
        reason: REFUSED.into(),
    };
    assert_eq!(completion.borrow().clone(), Some(Err(refused.clone())));
    assert_eq!(w.runtime.wait(run).await.unwrap_err(), refused);
    w.assert_checked_once(run);
    w.assert_unregistered();
    w.assert_intent_retired(run, &incarnation);
    w.assert_other_generation_still_protected(run);
}

#[derive(Clone, Copy, Debug)]
enum Failure {
    FinalCheck,
    ProviderRefusal,
    StopWhileAdmitting,
    ProviderPanic,
}

#[tokio::test]
async fn an_asynchronous_admission_that_does_not_register_releases_only_its_own_scratch() {
    for failure in [
        Failure::FinalCheck,
        Failure::ProviderRefusal,
        Failure::StopWhileAdmitting,
        Failure::ProviderPanic,
    ] {
        let mut w = World::new(true, true);
        *w.model.admit_outcome.lock().unwrap() = match failure {
            Failure::ProviderRefusal => AdmitOutcome::Refuse,
            Failure::ProviderPanic => AdmitOutcome::Panic,
            _ => AdmitOutcome::Admit,
        };
        assert!(w.scratch.archive_snapshot(THREAD).is_some(), "{failure:?}");
        w.refuse_through_authority(false);
        let run = w
            .runtime
            .delegate_chat(THREAD, Role::Orchestrator, "intake".into(), intake_chat())
            .unwrap();
        let incarnation = w.incarnation(run);
        w.model.admit_entered.notified().await;
        // Another generation registers while this one waits on the provider.
        let sole = register_other_generation(&w.scratch, run);
        assert!(sole, "{failure:?}");
        match failure {
            Failure::StopWhileAdmitting => w.runtime.stop(run, crate::StopScope::SelfOnly).unwrap(),
            _ => w.model.admit_release.add_permits(1),
        }
        let error = w
            .runtime
            .wait_admission_of(run, &incarnation)
            .await
            .unwrap_err();
        match failure {
            Failure::FinalCheck => assert_eq!(
                error,
                RuntimeError::Model {
                    reason: REFUSED.into()
                }
            ),
            Failure::ProviderRefusal | Failure::ProviderPanic => {
                assert!(matches!(error, RuntimeError::Model { .. }), "{error:?}");
            }
            Failure::StopWhileAdmitting => {
                assert!(matches!(error, RuntimeError::RunTerminated { .. }));
            }
        }
        // The final check is reached only by an admission the provider let through.
        let reached = usize::from(matches!(failure, Failure::FinalCheck));
        assert_eq!(w.probe.calls.load(Ordering::SeqCst), reached, "{failure:?}");
        w.assert_unregistered();
        if !matches!(failure, Failure::StopWhileAdmitting) {
            w.assert_intent_retired(run, &incarnation);
        }
        w.assert_host_input_dropped(
            PROMPT,
            if matches!(failure, Failure::FinalCheck) {
                storage::INTAKE_UNVERIFIED
            } else {
                "spawn_failed"
            },
        );
        w.assert_other_generation_still_protected(run);
    }
}

#[tokio::test]
async fn a_startup_failure_that_the_final_check_also_refuses_keeps_both_reasons() {
    let w = World::new(false, true);
    let sql = rusqlite::Connection::open(&w.config.db_path).unwrap();
    sql.execute_batch(
        "CREATE TRIGGER reject_intent BEFORE INSERT ON resume_intents
         BEGIN SELECT RAISE(ABORT, 'snapshot intent unavailable'); END;",
    )
    .unwrap();
    let run = w.runtime.reserve_run_id();
    w.runtime.bind_thread_root(THREAD, run).unwrap();
    w.refuse_by_injection(true);
    let error = w
        .runtime
        .try_spawn_run_with_handoff(
            run,
            None,
            Role::Worker,
            "work".into(),
            RunConfig::default(),
            RunContinuation::Fresh,
            None,
        )
        .err()
        .expect("the caller still receives the startup error");
    assert!(
        error.to_string().contains("snapshot intent unavailable"),
        "{error}"
    );
    assert_eq!(w.runtime.admission_failure(run), Some(injected()));
    assert_eq!(w.runtime.wait(run).await.unwrap_err(), injected());
    w.assert_checked_once(run);
    w.assert_unregistered();
    w.assert_other_generation_still_protected(run);
}

#[tokio::test]
async fn a_refused_candidate_changes_nothing_the_activation_could_not_undo() {
    let w = World::new(false, true);
    let run = w.runtime.reserve_run_id();
    let execution = ExecutionControl::new(false);
    let mut intents = w.runtime.shared.spawn_intents.lock().unwrap();
    intents.insert(
        run,
        cancellation::SpawnIntent {
            execution: Some(execution.clone()),
            ..Default::default()
        },
    );
    w.refuse_by_injection(false);
    let refused = w.runtime.build_run_candidate(
        run,
        None,
        Role::Worker,
        "work".into(),
        RunConfig::default(),
        RunContinuation::Fresh,
        None,
        execution.clone(),
        &intents,
    );
    assert_eq!(refused.err(), Some(injected()));
    assert_eq!(w.probe.calls.load(Ordering::SeqCst), 1);
    assert!(
        intents
            .get(&run)
            .and_then(|intent| intent.execution.as_ref())
            .is_some_and(|current| Arc::ptr_eq(current, &execution))
    );
    assert!(w.runtime.shared.admissions.lock().unwrap().is_empty());
    assert!(w.scratch.archive_snapshot(THREAD).is_some());
    drop(intents);
    assert!(w.runtime.list_agents().is_empty());
    assert!(w.runtime.resume_intents().unwrap().is_empty());
}

fn saved_messages(w: &World, run: RunId) -> Vec<providers::Message> {
    let record = w
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    serde_json::from_str(&record.messages_json).unwrap()
}

fn count_user_text(messages: &[providers::Message], wanted: &str) -> usize {
    messages
        .iter()
        .filter(|message| message.role == providers::Role::User)
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, providers::ContentBlock::Text { text } if text == wanted))
        .count()
}

#[tokio::test]
async fn an_adopted_input_stays_delivered_and_is_not_replayed_when_the_final_check_refuses() {
    let first = World::new(false, false);
    let run = first
        .runtime
        .delegate_chat(THREAD, Role::Worker, "first".into(), RunConfig::default())
        .unwrap();
    first.model.complete_entered.notified().await;
    first.runtime.cancel(run).unwrap();
    first.runtime.wait(run).await.unwrap();

    // The same store, a new process: the saved conversation continues cold.
    let second = first.reopen();
    let second_model = second.model.clone();
    assert_eq!(second.runtime.latest_chat_run(THREAD).unwrap(), Some(run));
    second.refuse_by_injection(false);
    let continued = second
        .runtime
        .continue_goal_with_model_update(
            run,
            "P2".into(),
            RunConfig {
                initial_prompt_id: Some("prompt-p2".into()),
                ..Default::default()
            },
            crate::ModelPreferenceUpdate::Keep,
        )
        .unwrap();
    assert_eq!(continued, run);
    let incarnation = second.incarnation(run);
    assert_eq!(second.runtime.admission_failure(run), Some(injected()));
    assert_eq!(second.runtime.wait(run).await.unwrap_err(), injected());
    assert_eq!(second.probe.calls.load(Ordering::SeqCst), 1);
    second.assert_unregistered();
    second.assert_intent_retired(run, &incarnation);
    // The input was adopted into the saved history with its receipt, and stays there once.
    assert_eq!(
        second.receipt_status("prompt-p2"),
        storage::HostInputStatus::Delivered
    );
    assert_eq!(count_user_text(&saved_messages(&second, run), "P2"), 1);
    let record = second
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    assert!(descriptor.admission_reservation_id.is_none());

    // The owner's Continue registers it, and the model receives the input once.
    second.runtime.set_registration_check_hook_for_test(None);
    assert_eq!(
        second
            .runtime
            .resume_chat(run, RunConfig::default())
            .unwrap(),
        run
    );
    second_model.complete_entered.notified().await;
    assert_eq!(
        second_model
            .inputs
            .lock()
            .unwrap()
            .iter()
            .filter(|text| text.as_str() == "P2")
            .count(),
        1
    );
    second.runtime.cancel(run).unwrap();
    second.runtime.wait(run).await.unwrap();
}

/// What the refused execution reports, whichever check refused it: the error is the same,
/// and only the reason recorded for the input differs (U0b-B01).
async fn assert_refused_with(w: &mut World, run: RunId, error: &RuntimeError, prompt_reason: &str) {
    assert_eq!(&w.runtime.wait(run).await.unwrap_err(), error);
    w.assert_unregistered();
    w.assert_host_input_dropped(PROMPT, prompt_reason);
}

#[tokio::test]
async fn an_intake_refused_before_registration_is_dropped_as_unverified() {
    let mut w = World::new(false, true);
    w.authority.0.store(false, Ordering::SeqCst);
    let run = w
        .runtime
        .delegate_chat(THREAD, Role::Orchestrator, "intake".into(), intake_chat())
        .unwrap();
    let refused = RuntimeError::Model {
        reason: REFUSED.into(),
    };
    assert_refused_with(&mut w, run, &refused, storage::INTAKE_UNVERIFIED).await;
    // The check that judges the registration was never reached.
    assert_eq!(w.probe.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_provider_refusal_in_the_words_of_the_intake_check_is_not_an_unverified_intake() {
    let mut w = World::new(true, true);
    *w.model.admit_outcome.lock().unwrap() = AdmitOutcome::RefuseAsTheIntakeCheck;
    let run = w
        .runtime
        .delegate_chat(THREAD, Role::Orchestrator, "intake".into(), intake_chat())
        .unwrap();
    w.model.admit_entered.notified().await;
    w.model.admit_release.add_permits(1);
    let refused = RuntimeError::Model {
        reason: REFUSED.into(),
    };
    assert_refused_with(&mut w, run, &refused, "spawn_failed").await;
}

#[tokio::test]
async fn an_injected_final_refusal_is_not_an_unverified_intake() {
    // An intake run refused by the injected hook, with a reason of its own.
    let mut w = World::new(false, true);
    w.refuse_by_injection(false);
    let run = w
        .runtime
        .delegate_chat(THREAD, Role::Orchestrator, "intake".into(), intake_chat())
        .unwrap();
    assert_refused_with(&mut w, run, &injected(), "spawn_failed").await;

    // An ordinary run refused in the very words of the intake check: it is no intake run.
    let mut w = World::new(false, true);
    let refused = RuntimeError::Model {
        reason: REFUSED.into(),
    };
    let injected_as_intake = refused.clone();
    w.runtime
        .set_registration_check_hook_for_test(Some(Arc::new(move |_: RunId| {
            Some(injected_as_intake.clone())
        })));
    let run = w
        .runtime
        .delegate_chat(
            THREAD,
            Role::Worker,
            "work".into(),
            RunConfig {
                initial_prompt_id: Some(PROMPT.into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_refused_with(&mut w, run, &refused, "spawn_failed").await;
}
