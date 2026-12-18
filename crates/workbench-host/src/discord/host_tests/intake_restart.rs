//! The intake conversation of a thread whose first start was refused is started again by the
//! owner's next send, in the same core and after a restart, and no other conversation is ever
//! taken for it (U0b). The runtime is the real one over a real store; only the model is a test
//! double, and every wait is for an event the double or the runtime emits.

use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc};
use workbench_protocol::ids::ProjectId as WireProject;
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordConnectionState, DiscordUnresolvedReason,
};

use super::*;
use crate::commands::{
    ChatInput, CommandService, ComposerRole, GoalInput, HostCommand, HostEvent, RejectKind,
};
use crate::ingress::CommandHost;
use crate::projects::StaticProjects;
use crate::provenance::local_desktop;

/// A model whose provider admission is a switch of the test and waits for a permit; its turns
/// never finish. Both the admission and the turn say which run they are for.
struct Gm {
    admission: AtomicBool,
    gate: Semaphore,
    entered: mpsc::UnboundedSender<String>,
    entries: AsyncMutex<mpsc::UnboundedReceiver<String>>,
    completed: mpsc::UnboundedSender<String>,
    completions: AsyncMutex<mpsc::UnboundedReceiver<String>>,
}

impl Gm {
    fn new(admission: bool) -> Arc<Self> {
        let (entered, entries) = mpsc::unbounded_channel();
        let (completed, completions) = mpsc::unbounded_channel();
        Arc::new(Self {
            admission: AtomicBool::new(admission),
            gate: Semaphore::new(0),
            entered,
            entries: AsyncMutex::new(entries),
            completed,
            completions: AsyncMutex::new(completions),
        })
    }

    async fn next_admission(&self) -> String {
        self.entries.lock().await.recv().await.unwrap()
    }

    async fn next_turn(&self) -> String {
        self.completions.lock().await.recv().await.unwrap()
    }
}

#[async_trait::async_trait]
impl AgentModel for Gm {
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "gm".into()
    }

    fn requires_admission(&self) -> bool {
        self.admission.load(Ordering::SeqCst)
    }

    async fn admit(
        &self,
        context: &AgentInvocationContext,
        _: runtime::Role,
    ) -> Result<(), runtime::RuntimeError> {
        self.entered.send(context.run_id.clone()).unwrap();
        self.gate.acquire().await.unwrap().forget();
        Ok(())
    }

    async fn complete(
        &self,
        context: &AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        self.completed.send(context.run_id.clone()).unwrap();
        std::future::pending().await
    }
}

fn service(rig: &Rig) -> CommandService {
    CommandService::new(rig.runtime.clone(), tokio::runtime::Handle::current())
        .with_sidebar_path(rig.config_dir().join("sidebar.json"))
}

fn chat(rig: &Rig, thread: &str, submission: &str) -> ChatInput {
    ChatInput {
        submission_id: submission.into(),
        project_root: Some(rig.root()),
        composer_role: ComposerRole::Orchestrator,
        attachments: Vec::new(),
        thread_id: thread.into(),
        text: format!("message {submission}"),
        skills: Vec::new(),
        model_preference: runtime::ModelPreferenceUpdate::Keep,
        fork_seed: None,
        thread_review: None,
    }
}

fn send(rig: &Rig, service: &mut CommandService, submission: &str) -> Vec<HostEvent> {
    service.submit_authorized(HostCommand::SendChat(chat(rig, THREAD, submission)))
}

fn accepted(events: &[HostEvent]) -> String {
    match events {
        [HostEvent::ChatAccepted { run_id, .. }] => run_id.clone(),
        other => panic!("a single acceptance was expected: {other:?}"),
    }
}

fn run_of(text: &str) -> RunId {
    text.parse().unwrap()
}

fn refuse_every_final_check(rig: &Rig) {
    rig.runtime
        .set_registration_check_hook_for_test(Some(Arc::new(|_| {
            Some(runtime::RuntimeError::Model {
                reason: "injected final-check refusal".into(),
            })
        })));
}

fn lift_the_refusal(rig: &Rig) {
    rig.runtime.set_registration_check_hook_for_test(None);
}

fn recorded_starts(rig: &Rig) -> i64 {
    rig.count(&format!(
        "SELECT COUNT(*) FROM thread_root_starts WHERE thread_id = '{THREAD}'"
    ))
}

fn connection(rig: &Rig) -> DiscordConnectionState {
    rig.host.refresh_status();
    match rig
        .host
        .project_status(&WireProject::new("p1").unwrap())
        .binding_status
    {
        DiscordBindingStatus::Binding(view) => view.sources.first().unwrap().connection.clone(),
        other => panic!("a binding was expected: {other:?}"),
    }
}

fn list_in_sidebar(rig: &Rig, run: &str) {
    let store = SidebarStore::new(rig.config_dir().join("sidebar.json"));
    let lock = store.lock().unwrap();
    let mut document = store.read_unlocked().unwrap();
    document.sidebar.threads[0].run_ids.push(run.to_owned());
    store.write(&lock, &document).unwrap();
}

/// X, the first start of the intake, is refused at the final registration check while the owner
/// has switched the binding off (a real refusal by the real authority); the next send, with
/// the binding back on, starts Y.
async fn refused_start_then_explicit_send(listed_in_sidebar: bool) {
    let gm = Gm::new(true);
    let rig = Rig::with_agent_model(false, gm.clone()).await;
    let mut service = service(&rig);
    let x = accepted(&send(&rig, &mut service, "sub-1"));
    assert_eq!(gm.next_admission().await, x);
    rig.write_config(false, false);
    gm.gate.add_permits(1);
    assert!(rig.runtime.wait(run_of(&x)).await.is_err());
    if listed_in_sidebar {
        list_in_sidebar(&rig, &x);
    }

    rig.write_config(false, true);
    gm.gate.add_permits(2);
    let y = accepted(&send(&rig, &mut service, "sub-2"));
    assert_ne!(x, y);
    assert_eq!(gm.next_admission().await, y);
    assert_eq!(gm.next_turn().await, y);
    assert!(
        rig.runtime
            .discord_intake_caller(run_of(&y), THREAD)
            .is_some()
    );
    // An unrelated background run registers while the host answers the authority's questions.
    let other =
        rig.runtime
            .delegate_background(runtime::Role::Worker, "hi".into(), Default::default());
    assert_eq!(gm.next_admission().await, other.to_string());
    assert_eq!(gm.next_turn().await, other.to_string());
    assert_eq!(recorded_starts(&rig), 2);
}

// Given: the first start of the intake refused by the provider-admission path
// When: the owner sends again in the same core
// Then: a new root Y is started and served as the intake
#[tokio::test]
async fn a_refused_first_start_is_started_again_by_the_next_send() {
    refused_start_then_explicit_send(false).await;
}

// Given: the same, with the refused root also listed among the thread's runs in the sidebar
// When: the owner sends again
// Then: the same result
#[tokio::test]
async fn a_refused_root_listed_in_the_sidebar_is_still_an_intake_root() {
    refused_start_then_explicit_send(true).await;
}

// Given: the first start refused synchronously by the final registration check
// When: the check is lifted and the owner sends again
// Then: Y runs and is the intake
#[tokio::test]
async fn a_synchronously_refused_first_start_is_started_again_by_the_next_send() {
    let gm = Gm::new(false);
    let rig = Rig::with_agent_model(false, gm.clone()).await;
    let mut service = service(&rig);
    refuse_every_final_check(&rig);
    let x = accepted(&send(&rig, &mut service, "sub-1"));
    assert!(rig.runtime.wait(run_of(&x)).await.is_err());
    lift_the_refusal(&rig);

    let y = accepted(&send(&rig, &mut service, "sub-2"));

    assert_ne!(x, y);
    assert_eq!(gm.next_turn().await, y);
    assert!(
        rig.runtime
            .discord_intake_caller(run_of(&y), THREAD)
            .is_some()
    );
}

// Given: the first start refused, and then the core restarted, for each kind of refusal
// When: the thread is judged and the owner sends
// Then: no refusal is remembered by the new core, the binding resolves and Y is started
#[tokio::test]
async fn after_a_restart_the_refused_start_neither_blocks_the_binding_nor_the_next_send() {
    for asynchronous in [false, true] {
        let gm = Gm::new(asynchronous);
        let mut rig = Rig::with_agent_model(false, gm.clone()).await;
        let mut old = service(&rig);
        let x = if asynchronous {
            let x = accepted(&send(&rig, &mut old, "sub-1"));
            assert_eq!(gm.next_admission().await, x);
            rig.write_config(false, false);
            gm.gate.add_permits(1);
            x
        } else {
            refuse_every_final_check(&rig);
            accepted(&send(&rig, &mut old, "sub-1"))
        };
        assert!(rig.runtime.wait(run_of(&x)).await.is_err());
        rig.write_config(false, true);

        drop(old);
        rig.restart();

        assert!(rig.runtime.admission_failure(run_of(&x)).is_none());
        assert_eq!(rig.host.live().len(), 1, "asynchronous={asynchronous}");
        gm.gate.add_permits(1);
        let mut fresh = service(&rig);
        let y = accepted(&send(&rig, &mut fresh, "sub-2"));
        assert_ne!(x, y);
        assert_eq!(gm.next_turn().await, y);
        assert!(
            rig.runtime
                .discord_intake_caller(run_of(&y), THREAD)
                .is_some()
        );
    }
}

// Given: the intake's first start refused and the core restarted, then the binding switched off
//        and an ordinary conversation started in the thread whose provider refuses it
// When: the binding is switched on after another restart
// Then: the thread holds a root that did not begin as an intake, so it is not the intake and no
//       intake is served from it, though the root the storage names is the refused intake
#[tokio::test]
async fn an_ordinary_conversation_behind_a_refused_intake_root_is_never_reused_as_the_intake() {
    let gm = Gm::new(false);
    let mut rig = Rig::with_agent_model(false, gm.clone()).await;
    let mut service_one = service(&rig);
    refuse_every_final_check(&rig);
    let x = accepted(&send(&rig, &mut service_one, "sub-1"));
    assert!(rig.runtime.wait(run_of(&x)).await.is_err());
    drop(service_one);
    rig.restart();
    rig.write_config(false, false);
    gm.admission.store(true, Ordering::SeqCst);
    let mut service_two = service(&rig);

    let z = accepted(&send(&rig, &mut service_two, "sub-z"));
    assert_eq!(gm.next_admission().await, z);
    refuse_every_final_check(&rig);
    gm.gate.add_permits(1);
    assert!(rig.runtime.wait(run_of(&z)).await.is_err());
    assert!(
        rig.runtime
            .restore_diagnostics(run_of(&z))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        rig.count(&format!(
            "SELECT COUNT(*) FROM thread_root_starts WHERE run_id = '{z}' AND intake_generation IS NULL"
        )),
        1
    );
    drop(service_two);
    // The runtime now moves the stored root to Z. Model a stale pointer to X explicitly:
    // the binding must still notice Z through its start record after restart.
    assert_eq!(
        rusqlite::Connection::open(rig.dir.path().join("host.db"))
            .unwrap()
            .execute(
                "UPDATE threads SET root_run_id = ?1 WHERE thread_id = ?2 AND root_run_id = ?3",
                rusqlite::params![x, THREAD, z],
            )
            .unwrap(),
        1
    );
    rig.restart();
    rig.write_config(false, true);

    assert!(rig.host.live().is_empty());
    assert!(rig.host.intake_config(THREAD).is_none());
    assert_eq!(
        connection(&rig),
        DiscordConnectionState::Unresolved {
            reason: DiscordUnresolvedReason::ThreadHasWorkHistory
        }
    );
}

// Given: a thread where the owner never sent anything and the binding is switched off
// When: an ordinary conversation is started there and the binding is switched on after a restart
// Then: the thread has work history and is not the intake
#[tokio::test]
async fn an_ordinary_conversation_in_a_fresh_thread_is_never_reused_as_the_intake() {
    let gm = Gm::new(false);
    let mut rig = Rig::with_agent_model(false, gm.clone()).await;
    rig.write_config(false, false);
    let mut service = service(&rig);

    let z = accepted(&send(&rig, &mut service, "sub-z"));
    assert_eq!(gm.next_turn().await, z);
    drop(service);
    rig.restart();
    rig.write_config(false, true);

    assert!(rig.host.live().is_empty());
    assert_eq!(
        connection(&rig),
        DiscordConnectionState::Unresolved {
            reason: DiscordUnresolvedReason::ThreadHasWorkHistory
        }
    );
}

fn command_host(rig: &Rig) -> CommandHost {
    let mut projects = StaticProjects::default();
    projects.insert(&WireProject::new("p1").unwrap(), rig.root());
    CommandHost::new(service(rig)).with_projects(projects)
}

// Given: the commit of the start record of the intake fails
// When: the same submission is sent again once the failure is gone
// Then: the first answer is a failure naming it, the resend is accepted rather than a conflict,
//       and the input has exactly one receipt
#[tokio::test]
async fn an_intake_chat_refused_while_its_root_is_recorded_is_accepted_when_sent_again() {
    let gm = Gm::new(false);
    let rig = Rig::with_agent_model(false, gm.clone()).await;
    let mut host = command_host(&rig);
    let database = rusqlite::Connection::open(rig.dir.path().join("host.db")).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER reject_root_start BEFORE INSERT ON thread_root_starts
             BEGIN SELECT RAISE(ABORT, 'injected root start failure'); END;",
        )
        .unwrap();

    let refused = host.submit_local(
        HostCommand::SendChat(chat(&rig, THREAD, "sub-1")),
        &local_desktop(),
    );
    database
        .execute_batch("DROP TRIGGER reject_root_start")
        .unwrap();
    let again = host.submit_local(
        HostCommand::SendChat(chat(&rig, THREAD, "sub-1")),
        &local_desktop(),
    );

    assert!(
        matches!(
            refused.as_slice(),
            [HostEvent::ChatRejected { kind: RejectKind::Failed, reason, .. }]
                if reason.contains("injected root start failure")
        ),
        "{refused:?}"
    );
    let run = accepted(&again);
    assert_eq!(gm.next_turn().await, run);
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM host_input_receipts WHERE prompt_id = 'sub-1'"),
        1
    );
}

// Given: the first start of the intake refused and settled
// When: a goal is submitted to the thread, and only then an explicit send follows
// Then: the goal starts no run and no root; the next send starts Y, whose admission and turn are
//       the first the provider sees
#[tokio::test]
async fn a_goal_does_not_start_the_intake_again_but_the_next_send_does() {
    let gm = Gm::new(false);
    let rig = Rig::with_agent_model(false, gm.clone()).await;
    let mut service = service(&rig);
    refuse_every_final_check(&rig);
    let x = accepted(&send(&rig, &mut service, "sub-1"));
    assert!(rig.runtime.wait(run_of(&x)).await.is_err());
    lift_the_refusal(&rig);
    let before = recorded_starts(&rig);
    gm.admission.store(true, Ordering::SeqCst);
    gm.gate.add_permits(1);

    let events = service.submit_authorized(HostCommand::SubmitGoal(GoalInput {
        project_root: Some(rig.root()),
        project_id: "p1".into(),
        thread_id: THREAD.into(),
        goal: "a goal".into(),
        references: Vec::new(),
        constraints: Vec::new(),
    }));

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, HostEvent::ChatAccepted { .. })),
        "{events:?}"
    );
    assert_eq!(recorded_starts(&rig), before);
    gm.gate.add_permits(1);
    let y = accepted(&send(&rig, &mut service, "sub-2"));
    assert_ne!(x, y);
    assert_eq!(gm.next_admission().await, y);
    assert_eq!(gm.next_turn().await, y);
}
