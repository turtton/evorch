//! What the owner sees of an intake input whose registration was refused, and that it stays
//! across a restart and across later starts (U0b PR B). The inputs go through a real ingress
//! host over the real runtime and store; only the model is a test double, and every wait is for
//! an event the projection, the runtime or the double emits.

use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc};
use workbench_protocol::errors::{ErrorCode, WorkbenchError};
use workbench_protocol::events::{Subscribe, SubscriptionScope, UiEvent};
use workbench_protocol::ids::{ProjectId as WireProject, SessionId, SubmissionId, ThreadId};
use workbench_protocol::namespaces::conversation::{GetInputDraft, InputDraft};
use workbench_protocol::namespaces::{ConversationEvent, ConversationQuery, ConversationReply};
use workbench_protocol::queries::{Query, QueryReply, ThreadQuery};
use workbench_protocol::views::{InputReceipt, InputReceiptState, NotDeliveredReason};

use super::*;
use crate::commands::{ChatInput, CommandService, ComposerRole, HostCommand, HostEvent};
use crate::ingress::CommandHost;
use crate::projects::StaticProjects;
use crate::provenance::local_desktop;

/// A model whose provider admission waits for a permit of the test and whose turns never
/// finish. It says which run each admission and turn is for, and keeps the user texts it was
/// given.
struct Gm {
    gate: Semaphore,
    entered: mpsc::UnboundedSender<String>,
    entries: AsyncMutex<mpsc::UnboundedReceiver<String>>,
    completed: mpsc::UnboundedSender<String>,
    completions: AsyncMutex<mpsc::UnboundedReceiver<String>>,
    texts: Mutex<Vec<(String, Vec<String>)>>,
    admission: bool,
}

impl Gm {
    fn new(admission: bool) -> Arc<Self> {
        let (entered, entries) = mpsc::unbounded_channel();
        let (completed, completions) = mpsc::unbounded_channel();
        Arc::new(Self {
            gate: Semaphore::new(0),
            entered,
            entries: AsyncMutex::new(entries),
            completed,
            completions: AsyncMutex::new(completions),
            texts: Mutex::default(),
            admission,
        })
    }

    async fn next_admission(&self) -> String {
        self.entries.lock().await.recv().await.unwrap()
    }

    async fn next_turn(&self) -> String {
        self.completions.lock().await.recv().await.unwrap()
    }

    fn texts_of(&self, run: &str) -> Vec<String> {
        self.texts
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(id, _)| id == run)
            .map(|(_, texts)| texts.clone())
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl AgentModel for Gm {
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "gm".into()
    }

    fn requires_admission(&self) -> bool {
        self.admission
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
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        let texts = messages
            .iter()
            .filter(|message| message.role == providers::Role::User)
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                providers::ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        self.texts
            .lock()
            .unwrap()
            .push((context.run_id.clone(), texts));
        self.completed.send(context.run_id.clone()).unwrap();
        std::future::pending().await
    }
}

fn command_host(rig: &Rig) -> CommandHost {
    let service = CommandService::new(rig.runtime.clone(), tokio::runtime::Handle::current())
        .with_sidebar_path(rig.config_dir().join("sidebar.json"));
    let mut projects = StaticProjects::default();
    projects.insert(&WireProject::new("p1").unwrap(), rig.root());
    CommandHost::new(service).with_projects(projects)
}

fn run_of(text: &str) -> RunId {
    text.parse().unwrap()
}

fn thread() -> ThreadId {
    ThreadId::new(THREAD).unwrap()
}

fn send(rig: &Rig, host: &mut CommandHost, submission: &str) -> String {
    let input = ChatInput {
        submission_id: submission.into(),
        project_root: Some(rig.root()),
        composer_role: ComposerRole::Orchestrator,
        attachments: Vec::new(),
        thread_id: THREAD.into(),
        text: format!("message {submission}"),
        skills: Vec::new(),
        model_preference: runtime::ModelPreferenceUpdate::Keep,
        fork_seed: None,
        thread_review: None,
    };
    match host
        .submit_local(HostCommand::SendChat(input), &local_desktop())
        .as_slice()
    {
        [HostEvent::ChatAccepted { run_id, .. }] => run_id.clone(),
        other => panic!("a single acceptance was expected: {other:?}"),
    }
}

fn refuse_every_final_check(rig: &Rig) {
    rig.runtime
        .set_registration_check_hook_for_test(Some(Arc::new(|_| {
            Some(runtime::RuntimeError::Model {
                reason: "injected final-check refusal".into(),
            })
        })));
}

fn query(host: &CommandHost, query: Query) -> Result<QueryReply, WorkbenchError> {
    host.handle_query(
        &SessionId::new("session").unwrap(),
        &query,
        &local_desktop(),
    )
}

fn receipts(host: &CommandHost) -> Vec<InputReceipt> {
    let reply = query(
        host,
        Query::Conversation(ConversationQuery::GetInputReceipts(ThreadQuery {
            thread: thread(),
            page: Default::default(),
        })),
    )
    .unwrap();
    let QueryReply::Conversation(ConversationReply::InputReceipts(page)) = reply else {
        panic!("receipts were expected")
    };
    page.items
}

fn receipt(host: &CommandHost, id: &str) -> InputReceipt {
    receipts(host)
        .into_iter()
        .find(|receipt| receipt.submission_id.as_str() == id)
        .unwrap_or_else(|| panic!("no receipt {id}"))
}

fn draft(host: &CommandHost, id: &str) -> Result<InputDraft, WorkbenchError> {
    let reply = query(
        host,
        Query::Conversation(ConversationQuery::GetInputDraft(GetInputDraft {
            thread: thread(),
            submission_id: SubmissionId::new(id).unwrap(),
        })),
    )?;
    let QueryReply::Conversation(ConversationReply::InputDraft(draft)) = reply else {
        panic!("a draft was expected")
    };
    Ok(draft)
}

fn subscribe(host: &CommandHost) -> crate::subscriptions::Subscription {
    host.projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap()
}

/// Reads `sub` until the receipt of `id` is announced as not delivered.
async fn until_not_delivered(sub: &mut crate::subscriptions::Subscription, id: &str) {
    loop {
        let envelope = sub.recv().await.expect("the subscription ended");
        if let UiEvent::Conversation(ConversationEvent::InputReceiptChanged { receipt }) =
            envelope.event
            && receipt.submission_id.as_str() == id
            && receipt.state == InputReceiptState::Dropped
            && receipt.not_delivered == Some(NotDeliveredReason::IntakeUnverified)
        {
            return;
        }
    }
}

/// A new core over the same store: the old host's background work is over and nothing of the
/// old process is held when the new one is built (the rig itself checks that one host remains).
async fn restart(rig: &mut Rig, host: CommandHost, sub: crate::subscriptions::Subscription) {
    host.projection().shutdown_background().await.unwrap();
    drop(sub);
    drop(host);
    rig.restart();
}

/// The input of `id` was refused as unverified and shows its words (its run is the thread's root).
fn assert_refused_with_words(host: &CommandHost, id: &str) {
    let refused = receipt(host, id);
    assert_eq!(refused.state, InputReceiptState::Dropped);
    assert_eq!(
        refused.not_delivered,
        Some(NotDeliveredReason::IntakeUnverified)
    );
    assert!(refused.preview.is_some());
    assert_eq!(
        draft(host, id).unwrap().text,
        format!("message {id}"),
        "{id}"
    );
}

/// The input of `id` was refused as unverified, and its words are neither shown nor given.
fn assert_refused_without_words(host: &CommandHost, id: &str) {
    let refused = receipt(host, id);
    assert_eq!(refused.state, InputReceiptState::Dropped);
    assert_eq!(
        refused.not_delivered,
        Some(NotDeliveredReason::IntakeUnverified)
    );
    assert_eq!(refused.preview, None);
    assert_eq!(draft(host, id).unwrap_err().code, ErrorCode::NotFound);
}

/// X, the first start of the intake, is refused at the final registration check because the
/// owner switched the binding off after it was accepted: a real refusal by the real authority.
/// Returns X once its refusal is announced and shown.
async fn refuse_the_first_start(
    rig: &Rig,
    gm: &Gm,
    host: &mut CommandHost,
    sub: &mut crate::subscriptions::Subscription,
) -> String {
    let x = send(rig, host, "sub-1");
    assert_eq!(gm.next_admission().await, x);
    rig.write_config(false, false);
    gm.gate.add_permits(1);
    assert!(rig.runtime.wait(run_of(&x)).await.is_err());
    until_not_delivered(sub, "sub-1").await;
    assert_refused_with_words(host, "sub-1");
    x
}

// Given: the first start X of the intake refused, then a restart, then a second start Y that runs
// When: the owner reads the inputs, then after another restart
// Then: X is still shown as not delivered, with its words until Y takes over as the thread's
//       root and without them after; Y is delivered and shows no reason, and the model saw
//       Y's words only
#[tokio::test]
async fn a_refused_start_stays_shown_when_a_later_start_runs_and_after_restarts() {
    let gm = Gm::new(true);
    let mut rig = Rig::with_agent_model(false, gm.clone()).await;
    let mut host = command_host(&rig);
    let mut sub = subscribe(&host);
    refuse_the_first_start(&rig, &gm, &mut host, &mut sub).await;

    restart(&mut rig, host, sub).await;
    let mut host = command_host(&rig);
    let sub = subscribe(&host);
    assert_refused_with_words(&host, "sub-1");

    // The owner switches the intake back on and sends again. The admission of this start is
    // ready before it is sent.
    rig.write_config(false, true);
    gm.gate.add_permits(1);
    let y = send(&rig, &mut host, "sub-2");
    assert_eq!(gm.next_admission().await, y);
    assert_eq!(gm.next_turn().await, y);
    let seen = gm.texts_of(&y).join("\n");
    assert!(seen.contains("message sub-2"), "{seen}");
    for leaked in ["message sub-1", "intake_unverified", "Not delivered"] {
        assert!(!seen.contains(leaked), "{leaked} reached the model: {seen}");
    }
    // The thread's root moved to Y when Y was accepted, and X, which was never saved, is now
    // attributed by the record of starts alone: its reason stays, its words are not offered.
    assert_refused_without_words(&host, "sub-1");
    assert_eq!(receipt(&host, "sub-2").not_delivered, None);

    rig.runtime
        .stop(run_of(&y), runtime::StopScope::SelfOnly)
        .unwrap();
    rig.runtime.wait(run_of(&y)).await.unwrap();
    restart(&mut rig, host, sub).await;
    let host = command_host(&rig);
    assert_refused_without_words(&host, "sub-1");
    assert_eq!(receipt(&host, "sub-2").not_delivered, None);
}

// Given: X refused, then Y started and refused too, each time by the authority
// When: the owner reads the inputs, and after another restart
// Then: both are shown as not delivered; X, no longer the thread's root and never saved, is
//       attributed by the record of starts alone and shows no words, while Y, now the root,
//       does; nothing was ever given to the model
#[tokio::test]
async fn a_second_refused_start_is_shown_and_the_first_one_stops_offering_its_words() {
    let gm = Gm::new(true);
    let mut rig = Rig::with_agent_model(false, gm.clone()).await;
    let mut host = command_host(&rig);
    let mut sub = subscribe(&host);
    let x = refuse_the_first_start(&rig, &gm, &mut host, &mut sub).await;
    assert!(gm.completions.lock().await.try_recv().is_err());

    restart(&mut rig, host, sub).await;
    let mut host = command_host(&rig);
    let mut sub = subscribe(&host);

    // The intake is switched on again; Y is accepted and then refused when the owner switches it
    // off while the provider admits it.
    rig.write_config(false, true);
    let y = send(&rig, &mut host, "sub-2");
    assert_ne!(x, y);
    assert_eq!(gm.next_admission().await, y);
    rig.write_config(false, false);
    gm.gate.add_permits(1);
    assert!(rig.runtime.wait(run_of(&y)).await.is_err());
    until_not_delivered(&mut sub, "sub-2").await;
    assert!(gm.completions.lock().await.try_recv().is_err());

    let check = |host: &CommandHost, rig: &Rig| {
        assert_refused_without_words(host, "sub-1");
        assert_refused_with_words(host, "sub-2");
        // The thread's root follows the accepted start, though neither run was ever saved: the
        // reasons do not depend on the root or on a saved run, only the words do.
        assert_eq!(
            rig.count(&format!(
                "SELECT COUNT(*) FROM threads WHERE thread_id = '{THREAD}' AND root_run_id = '{y}'"
            )),
            1
        );
        for run in [&x, &y] {
            assert_eq!(
                rig.count(&format!(
                    "SELECT COUNT(*) FROM run_contexts WHERE run_id = '{run}'"
                )),
                0
            );
        }
    };
    check(&host, &rig);
    restart(&mut rig, host, sub).await;
    let host = command_host(&rig);
    check(&host, &rig);
}

// Given: the first start refused by the injected final-check refusal, not by the authority
// Then: it is dropped, and no reason says the intake could not be verified
#[tokio::test]
async fn an_injected_final_refusal_is_dropped_without_the_unverified_reason() {
    let gm = Gm::new(false);
    let rig = Rig::with_agent_model(false, gm.clone()).await;
    let mut host = command_host(&rig);
    refuse_every_final_check(&rig);
    let x = send(&rig, &mut host, "sub-1");
    assert!(rig.runtime.wait(run_of(&x)).await.is_err());

    let dropped = receipt(&host, "sub-1");
    assert_eq!(dropped.state, InputReceiptState::Dropped);
    assert_eq!(dropped.not_delivered, None);
}

// Given: a current Discord intake and an installed GitHub host whose binding names its thread
// When: the owner sends a message
// Then: the one resolution is still Discord's, and the root is a Discord intake
#[tokio::test]
async fn discord_current_intake_resolution_unchanged() {
    let gm = Gm::new(false);
    let rig = Rig::with_agent_model(false, gm.clone()).await;
    let config = rig.config_dir().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{text}\n[github.bindings.app]\nenabled = true\nproject_root = \"{}\"\nintake_thread = \"{THREAD}\"\nrepos = [\"octo/app\"]\n",
            rig.root().display()
        ),
    )
    .unwrap();
    let _github =
        crate::github::host::install(&rig.runtime, &rig.config_dir(), rig.storage.handle());
    assert!(crate::github::host::intake_config(&rig.config_dir(), THREAD).is_none());
    let mut host = command_host(&rig);

    let run = send(&rig, &mut host, "sub-1");

    assert_eq!(gm.next_turn().await, run);
    assert_eq!(
        rig.runtime.saved_intake_kind(&run),
        Some(runtime::IntakeKind::Discord)
    );
    rig.runtime
        .stop(run_of(&run), runtime::StopScope::SelfOnly)
        .unwrap();
    rig.runtime.wait(run_of(&run)).await.unwrap();
}
