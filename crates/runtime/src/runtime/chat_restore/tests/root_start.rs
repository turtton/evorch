//! The record of how a new conversation root began is written with the input that starts it,
//! and an intake root is judged by it (U0b).
use super::*;
use crate::discord_intake::{
    DiscordIntakeAuthority, IntakeClaim, REFUSED,
    tests::{Authority, THREAD, intake_config},
};
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use storage::thread_root_start::ThreadRootStart;
use tokio::sync::{Notify, Semaphore};

const PROMPT_INTAKE: &str = "prompt-intake";
const PROMPT_CHAT: &str = "prompt-chat";
const CHAT: &str = "chat-thread";

pub(super) fn starts(runtime: &AgentRuntime, thread: &str) -> Vec<ThreadRootStart> {
    runtime
        .with_storage_reader(|db| db.thread_root_starts(thread))
        .unwrap()
        .unwrap()
}

fn intake_generation() -> String {
    config::IntakeGeneration::new(7, 1).to_string()
}

fn intake() -> RunConfig {
    RunConfig {
        initial_prompt_id: Some(PROMPT_INTAKE.into()),
        ..intake_config()
    }
}

fn ordinary() -> RunConfig {
    RunConfig {
        initial_prompt_id: Some(PROMPT_CHAT.into()),
        ..RunConfig::default()
    }
}

fn declare_authority(fixture: &Fixture) {
    fixture
        .runtime
        .declare_discord_intake(Arc::new(Authority(AtomicBool::new(true))));
}

fn saved_run(fixture: &Fixture, run: RunId) -> bool {
    fixture
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .is_some()
}

/// Admission is a switch of the test, read at every spawn; `admit` waits for a permit and says
/// when it was entered. Its turns never finish.
pub(super) struct GateModel {
    admission: AtomicBool,
    pub(super) entered: Notify,
    pub(super) gate: Semaphore,
}

impl GateModel {
    pub(super) fn new(admission: bool) -> Arc<Self> {
        Arc::new(Self {
            admission: AtomicBool::new(admission),
            entered: Notify::new(),
            gate: Semaphore::new(0),
        })
    }
}

#[async_trait::async_trait]
impl AgentModel for GateModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "gate".into()
    }

    fn requires_admission(&self) -> bool {
        self.admission.load(Ordering::SeqCst)
    }

    async fn admit(&self, _: &crate::AgentInvocationContext, _: Role) -> Result<(), RuntimeError> {
        self.entered.notify_one();
        self.gate.acquire().await.unwrap().forget();
        Ok(())
    }

    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        std::future::pending().await
    }
}

// Given: a chat started for an ordinary conversation and one for an intake
// When: each first input is accepted
// Then: each root has its start record, with the intake generation only for the intake
#[tokio::test]
async fn a_new_root_is_recorded_as_ordinary_or_as_an_intake() {
    let fixture = Fixture::new();
    declare_authority(&fixture);
    let ordinary_run = fixture
        .runtime
        .delegate_chat(CHAT, Role::Worker, "hi".into(), ordinary())
        .unwrap();
    let intake_run = fixture
        .runtime
        .delegate_chat(THREAD, Role::Orchestrator, "hi".into(), intake())
        .unwrap();

    let ordinary_starts = starts(&fixture.runtime, CHAT);
    assert_eq!(ordinary_starts.len(), 1);
    assert_eq!(ordinary_starts[0].run_id, ordinary_run.to_string());
    assert_eq!(ordinary_starts[0].intake_generation, None);
    let intake_starts = starts(&fixture.runtime, THREAD);
    assert_eq!(intake_starts.len(), 1);
    assert_eq!(intake_starts[0].run_id, intake_run.to_string());
    assert_eq!(
        intake_starts[0].intake_generation.as_deref(),
        Some(intake_generation().as_str())
    );
    assert_eq!(
        fixture
            .runtime
            .host_input_receipts(&[PROMPT_INTAKE.to_string(), PROMPT_CHAT.to_string()])
            .unwrap()
            .len(),
        2
    );
}

// Given: a start whose provider admission has not finished
// When: the record is read before and after the run is registered
// Then: it is durable before anything of the run is saved or published, and still there once the
//       run is registered but has run nothing yet
#[tokio::test]
async fn the_start_is_durable_before_the_run_is_saved_or_published() {
    let model = GateModel::new(true);
    let fixture = Fixture::with_model(model.clone());
    declare_authority(&fixture);
    let run = fixture
        .runtime
        .delegate_chat(THREAD, Role::Orchestrator, "hi".into(), intake())
        .unwrap();
    model.entered.notified().await;

    assert_eq!(starts(&fixture.runtime, THREAD).len(), 1);
    assert!(!saved_run(&fixture, run));
    assert!(fixture.runtime.inspect_agent(run).is_err());

    model.admission.store(false, Ordering::SeqCst);
    let synchronous = fixture
        .runtime
        .delegate_chat(CHAT, Role::Worker, "hi".into(), ordinary())
        .unwrap();
    // The current-thread runtime has not run the new agent loop: registered, nothing saved.
    assert!(fixture.runtime.inspect_agent(synchronous).is_ok());
    assert_eq!(starts(&fixture.runtime, CHAT).len(), 1);
    assert!(!saved_run(&fixture, synchronous));
    model.gate.add_permits(1);
}

// Given: an intake config of the wrong role, with skill mentions, or with a fork seed
// When: a chat is started with it
// Then: it is refused before any write: no receipt, no start record, no root bound
#[tokio::test]
async fn a_malformed_intake_is_refused_before_anything_is_written() {
    let fixture = Fixture::new();
    declare_authority(&fixture);
    let refused = || RuntimeError::Model {
        reason: REFUSED.into(),
    };
    let mut mentions = intake();
    mentions.skill_mentions = vec!["some-skill".into()];
    let seed = crate::restore::ChatForkSeed {
        source_run_id: "run-source".into(),
        context_len: 1,
    };
    let cases = [
        fixture
            .runtime
            .delegate_chat(THREAD, Role::Worker, "hi".into(), intake()),
        fixture
            .runtime
            .delegate_chat(THREAD, Role::Orchestrator, "hi".into(), mentions),
        fixture.runtime.delegate_chat_seeded(
            THREAD,
            Role::Orchestrator,
            "hi".into(),
            intake(),
            Some(seed),
        ),
    ];
    for case in cases {
        assert_eq!(case.unwrap_err(), refused());
    }
    assert!(starts(&fixture.runtime, THREAD).is_empty());
    assert!(
        fixture
            .runtime
            .host_input_receipts(&[PROMPT_INTAKE.to_string()])
            .unwrap()
            .is_empty()
    );
    assert_eq!(fixture.runtime.latest_chat_run(THREAD).unwrap(), None);
}

fn reject_root_starts(fixture: &Fixture) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_root_start BEFORE INSERT ON thread_root_starts
             BEGIN SELECT RAISE(ABORT, 'injected root start failure'); END;",
        )
        .unwrap();
    connection
}

fn gate_is_clear(runtime: &AgentRuntime, thread: &str) {
    for scope in [format!("t:{thread}"), String::new()] {
        let stamp = runtime.retention_gate_stamp(&scope);
        assert_eq!((stamp.pending, stamp.failed), (0, 0), "{scope}");
    }
}

// Given: the commit of the start record fails, for an ordinary and for an intake chat
// When: the first input is submitted
// Then: the whole acceptance is rolled back and the thread's retention is not held by it, and
//       the same chat is accepted once the failure is gone
#[tokio::test]
async fn a_failed_start_record_rolls_back_the_acceptance_and_holds_nothing() {
    let fixture = Fixture::new();
    declare_authority(&fixture);
    let connection = reject_root_starts(&fixture);
    for (thread, role, config) in [
        (CHAT, Role::Worker, ordinary()),
        (THREAD, Role::Orchestrator, intake()),
    ] {
        let error = fixture
            .runtime
            .delegate_chat(thread, role, "hi".into(), config.clone())
            .unwrap_err();
        assert!(
            error.to_string().contains("injected root start failure"),
            "{error}"
        );
        assert!(starts(&fixture.runtime, thread).is_empty());
        assert!(
            fixture
                .runtime
                .host_input_receipts(&[config.initial_prompt_id.clone().unwrap()])
                .unwrap()
                .is_empty()
        );
        assert_eq!(fixture.runtime.latest_chat_run(thread).unwrap(), None);
        gate_is_clear(&fixture.runtime, thread);
    }
    connection
        .execute_batch("DROP TRIGGER reject_root_start")
        .unwrap();
    for (thread, role, config) in [
        (CHAT, Role::Worker, ordinary()),
        (THREAD, Role::Orchestrator, intake()),
    ] {
        fixture
            .runtime
            .delegate_chat(thread, role, "hi".into(), config)
            .unwrap();
        assert_eq!(starts(&fixture.runtime, thread).len(), 1);
        gate_is_clear(&fixture.runtime, thread);
    }
}

// Given: a saved conversation that holds a pending approval reference
// When: a follow-up chat's acceptance fails at the start record, then succeeds
// Then: the failure leaves the reference unconsumed and the success consumes it
#[tokio::test]
async fn a_failed_start_record_does_not_consume_the_pending_reference() {
    let fixture = Fixture::new();
    let first = fixture
        .runtime
        .delegate_chat(CHAT, Role::Worker, "first".into(), RunConfig::default())
        .unwrap();
    fixture.runtime.wait(first).await.unwrap();
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(first).unwrap().unwrap();
    let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    descriptor.pending_reference_id = Some("reference".into());
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    fixture
        .storage
        .handle()
        .save_assistant_reference(&storage::AssistantReferenceRow {
            reference_id: "reference".into(),
            source_run_id: first.to_string(),
            turn_end: 1,
            text: "Proceed?".into(),
            consumed: false,
            created_at_ns: 1,
        })
        .unwrap();
    let consumed = || {
        fixture
            .storage
            .handle()
            .assistant_reference("reference")
            .unwrap()
            .unwrap()
            .consumed
    };
    let connection = reject_root_starts(&fixture);

    fixture
        .runtime
        .delegate_chat(CHAT, Role::Worker, "second".into(), RunConfig::default())
        .unwrap_err();
    assert!(!consumed());
    connection
        .execute_batch("DROP TRIGGER reject_root_start")
        .unwrap();
    fixture
        .runtime
        .delegate_chat(CHAT, Role::Worker, "second".into(), RunConfig::default())
        .unwrap();

    assert!(consumed());
}

/// What the host's own eligibility does inside the authority: read the start records and ask
/// whether a saved run is an intake. It also notes whether `admissions` was held by the caller.
struct ReadingAuthority {
    runtime: OnceLock<AgentRuntime>,
    calls: AtomicUsize,
    reads_under_admissions: AtomicUsize,
}

impl DiscordIntakeAuthority for ReadingAuthority {
    fn is_current(&self, claim: IntakeClaim<'_>) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let runtime = self.runtime.get().unwrap();
        let held = matches!(
            runtime.shared.admissions.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        let recorded = starts(runtime, claim.thread);
        for start in &recorded {
            runtime.is_saved_discord_intake(&start.run_id);
        }
        if held {
            self.reads_under_admissions.fetch_add(1, Ordering::SeqCst);
        }
        claim.thread == THREAD
    }
}

// Given: an authority that reads the start records and the saved-intake predicate, as the host's
//        eligibility does, for a synchronous and for an asynchronous admission
// When: an intake and an unrelated chat are registered
// Then: the final registration, which holds the admissions, ran those reads to completion and
//       neither registration is blocked
#[tokio::test]
async fn the_authority_reads_start_records_while_the_final_registration_holds_the_admissions() {
    for admission in [false, true] {
        let model = GateModel::new(admission);
        let fixture = Fixture::with_model(model.clone());
        let authority = Arc::new(ReadingAuthority {
            runtime: OnceLock::new(),
            calls: AtomicUsize::new(0),
            reads_under_admissions: AtomicUsize::new(0),
        });
        authority.runtime.set(fixture.runtime.clone()).ok().unwrap();
        fixture.runtime.declare_discord_intake(authority.clone());
        let run = fixture
            .runtime
            .delegate_chat(THREAD, Role::Orchestrator, "hi".into(), intake())
            .unwrap();
        if admission {
            model.entered.notified().await;
            model.gate.add_permits(2);
            fixture.runtime.wait_admission(run).await.unwrap();
        }
        let other = fixture
            .runtime
            .delegate_chat(CHAT, Role::Worker, "hi".into(), ordinary())
            .unwrap();
        if admission {
            fixture.runtime.wait_admission(other).await.unwrap();
        }
        assert!(fixture.runtime.inspect_agent(run).is_ok());
        assert!(fixture.runtime.inspect_agent(other).is_ok());
        assert!(authority.calls.load(Ordering::SeqCst) >= 2);
        assert!(
            authority.reads_under_admissions.load(Ordering::SeqCst) >= 1,
            "admission={admission}"
        );
    }
}

// Given: a root that began as an intake whose start was refused and settled
// When: the retry condition is asked in each state of a start
// Then: only a refused, never registered intake root satisfies it
#[tokio::test]
async fn only_a_refused_unregistered_intake_start_may_be_started_again() {
    let model = GateModel::new(true);
    let fixture = Fixture::with_model(model.clone());
    declare_authority(&fixture);
    let pending = fixture
        .runtime
        .delegate_chat(THREAD, Role::Orchestrator, "hi".into(), intake())
        .unwrap();
    model.entered.notified().await;
    assert!(!fixture.runtime.failed_intake_start(pending), "pending");
    model.gate.add_permits(1);
    fixture.runtime.wait_admission(pending).await.unwrap();
    assert!(!fixture.runtime.failed_intake_start(pending), "registered");

    let refusing = RuntimeError::Model {
        reason: "injected final-check refusal".into(),
    };
    let refuse = |config: RunConfig, role: Role, thread: &str| {
        let fixture = Fixture::new();
        declare_authority(&fixture);
        let refusing = refusing.clone();
        fixture
            .runtime
            .set_registration_check_hook_for_test(Some(Arc::new(move |_| Some(refusing.clone()))));
        let run = fixture
            .runtime
            .delegate_chat(thread, role, "hi".into(), config)
            .unwrap();
        (fixture, run)
    };
    let (intake_fixture, refused_intake) = refuse(intake(), Role::Orchestrator, THREAD);
    assert_eq!(
        intake_fixture
            .runtime
            .wait(refused_intake)
            .await
            .unwrap_err(),
        refusing
    );
    assert!(intake_fixture.runtime.failed_intake_start(refused_intake));
    let (chat_fixture, refused_chat) = refuse(ordinary(), Role::Worker, CHAT);
    chat_fixture.runtime.wait(refused_chat).await.unwrap_err();
    assert!(
        !chat_fixture.runtime.failed_intake_start(refused_chat),
        "ordinary"
    );
}
