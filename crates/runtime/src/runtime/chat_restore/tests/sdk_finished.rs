//! A finished run served by the Claude Agent SDK backend cannot be continued: its session ended
//! with it. Whether a continuation goes to the SDK is the model's answer for the request the
//! continuation would send (the real routing is covered in `compose/tests/continuation_sdk.rs`);
//! these tests cover what the runtime asks, with which input, and what it does with the answer.
use super::resume::wait_for_waiting;
use super::stop_confirmation::host_services;
use super::*;
use crate::runtime::child_renewal::{FinishedEntry, RootContinuation, SdkRoute};
use crate::sdk_finished::{self as finished, Basis, ContinueInput};
use providers::provider::claude_agent_sdk::{
    AcceptedInput, hold_run_end_for_tests, pending_of, refuse_stop_for_tests, run_copy_dir,
    write_finished_mark_for_tests,
};

type Decide =
    Box<dyn Fn(&crate::AgentInvocationContext, &[crate::RoutePinRecord]) -> bool + Send + Sync>;

/// What one question about a continuation carried.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
    run_id: String,
    category: Option<String>,
    profile: Option<String>,
}

/// A model that says where a continuation goes by `decide`, and remembers what it was asked.
pub(super) struct RoutingStub {
    decide: Decide,
    asked: std::sync::Mutex<Vec<Asked>>,
    /// The pins the model reports for every run, for its snapshot.
    pins: std::sync::Mutex<Vec<crate::RoutePinRecord>>,
}

#[async_trait::async_trait]
impl AgentModel for RoutingStub {
    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        CompletingModel
            .complete(context, role, messages, tools)
            .await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    fn route_pins(&self, _run_id: &str) -> Vec<crate::RoutePinRecord> {
        self.pins.lock().unwrap().clone()
    }

    fn continuation_uses_sdk(
        &self,
        invocation: &crate::AgentInvocationContext,
        _: Role,
        pins: &[crate::RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        self.asked.lock().unwrap().push(Asked {
            run_id: invocation.run_id.clone(),
            category: invocation.category.clone(),
            profile: invocation
                .model_preference
                .as_ref()
                .map(|preference| preference.profile.clone()),
        });
        Ok((self.decide)(invocation, pins))
    }
}

impl RoutingStub {
    /// The questions asked since the last call.
    fn asked(&self) -> Vec<Asked> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

pub(super) fn fixture_with(
    decide: impl Fn(&crate::AgentInvocationContext, &[crate::RoutePinRecord]) -> bool
    + Send
    + Sync
    + 'static,
) -> (Fixture, Arc<RoutingStub>) {
    let stub = Arc::new(RoutingStub {
        decide: Box::new(decide),
        asked: std::sync::Mutex::default(),
        pins: std::sync::Mutex::default(),
    });
    (Fixture::with_model(stub.clone()), stub)
}

pub(super) fn pin(chain: &str, position: usize, model: &str) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: chain.into(),
        position,
        profile: "claude".into(),
        model: model.into(),
        attributes: config::ModelAttributes::default(),
    }
}

/// The pins a run saves once the SDK backend has answered in its history.
pub(super) fn sdk_answered() -> Vec<crate::RoutePinRecord> {
    vec![
        pin("@backend", 0, "agent-sdk"),
        pin("@first-sdk-end", 2, ""),
    ]
}

/// Rewrites the saved route pins of `run`, as another backend's run would have saved them.
pub(super) fn save_pins(fixture: &Fixture, run: RunId, pins: Vec<crate::RoutePinRecord>) {
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    descriptor.route_pins = pins;
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

// Given: a Done root whose history the SDK backend answered in, and whose SDK session is gone,
//        in a core whose records cannot show that no session record is left (no process ledger)
// When: a follow-up is sent to it
// Then: it is refused with the reason before any run is registered or model input is sent; the
//       model was asked about this run's own request (the continuation that is allowed is
//       covered by the SDK E2E `finished_continuation`)
#[tokio::test]
async fn follow_up_to_a_finished_sdk_root_is_refused_with_a_reason() {
    let (fixture, stub) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    save_pins(&fixture, run, sdk_answered());

    let result = fixture
        .runtime
        .continue_goal(run, "again".into(), RunConfig::default());

    let Err(RuntimeError::RunRestoreFailed {
        reason: RunRestoreFailure::UnsupportedConfig(reason),
        ..
    }) = result
    else {
        panic!("expected a refused restore, got {result:?}");
    };
    assert!(reason.contains("Claude Agent SDK") && reason.contains("new run or thread"));
    assert!(reason.contains("nothing was sent"), "{reason}");
    assert!(!reason.contains("/continue"), "{reason}");
    assert_eq!(
        *fixture.runtime.entry(run).unwrap().phase_rx.borrow(),
        AgentRunPhase::Done
    );
    let asked = stub.asked();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].run_id, run.to_string());
}

// Given: Done roots that never saw an SDK answer: no backend facts, a native pin, and an SDK pin
//        the run never used
// When: a follow-up is sent to each
// Then: all continue exactly as before, without the model being asked where it goes
#[tokio::test]
async fn follow_up_to_a_finished_non_sdk_root_still_continues() {
    for pins in [
        Vec::new(),
        vec![pin("@backend", 0, "native")],
        vec![pin("@backend", 0, "agent-sdk")],
    ] {
        let (fixture, stub) = fixture_with(|_, _| true);
        let run = fixture.terminal().await;
        save_pins(&fixture, run, pins);

        fixture
            .runtime
            .continue_goal(run, "again".into(), RunConfig::default())
            .unwrap();
        assert!(stub.asked().is_empty());
    }
}

// Given: a Done root the SDK answered in, whose continuation the model sends elsewhere
// When: a follow-up is sent to it
// Then: it continues, and the model was asked once
#[tokio::test]
async fn follow_up_that_leaves_the_sdk_continues() {
    let (fixture, stub) = fixture_with(|_, _| false);
    let run = fixture.terminal().await;
    save_pins(&fixture, run, sdk_answered());

    fixture
        .runtime
        .continue_goal(run, "again".into(), RunConfig::default())
        .unwrap();

    assert_eq!(stub.asked().len(), 1);
}

// Given: a finished child whose history the SDK backend answered in and whose SDK session is
//        gone, and one that it did not answer
// When: its parent asks whether it can be continued, and each is restored as its parent's own
//       send and as any other delivery
// Then: both are continuable; only the parent's send restores the SDK child, from a host summary
#[tokio::test]
async fn a_finished_sdk_child_is_continued_only_by_its_parents_send() {
    let (fixture, _) = fixture_with(|_, _| true);
    let parent = fixture.terminal().await;
    let spawn_child = || {
        fixture
            .runtime
            .spawn_reserved(
                fixture.runtime.reserve_run_id(),
                Some(parent),
                Role::Worker,
                "child",
                RunConfig::default(),
            )
            .unwrap()
    };
    let sdk_child = spawn_child();
    let native_child = spawn_child();
    for child in [sdk_child, native_child] {
        fixture.runtime.wait(child).await.unwrap();
    }
    save_pins(&fixture, sdk_child, sdk_answered());
    save_pins(&fixture, native_child, vec![pin("@backend", 0, "native")]);

    for child in [sdk_child, native_child] {
        fixture
            .runtime
            .continuation_availability(parent, child)
            .unwrap();
    }

    let store = fixture.runtime.shared.run_store.get().unwrap();
    for (child, basis) in [
        (sdk_child, Some(crate::sdk_finished::Basis::Input)),
        (native_child, None),
    ] {
        let bundle = store.restore_bundle(child).unwrap().unwrap();
        let descriptor: RunRestoreDescriptor =
            serde_json::from_str(&bundle.record.config_json).unwrap();
        let (_, needed, _) = fixture
            .runtime
            .renew_child(
                &bundle,
                &descriptor,
                crate::runtime::child_renewal::ChildEntry::ParentSend,
            )
            .unwrap();
        assert_eq!(needed, basis, "{child}");
        let other = fixture.runtime.renewed_child_state(&bundle, &descriptor);
        assert_eq!(other.is_ok(), basis.is_none(), "{child}: {:?}", other.err());
    }
}

fn chain_pin(profile: &str) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: "worker".into(),
        position: 0,
        profile: profile.into(),
        model: "model".into(),
        attributes: config::ModelAttributes::default(),
    }
}

fn selection(profile: &str) -> crate::ModelPreference {
    crate::ModelPreference {
        profile: profile.into(),
        model: None,
        speed: config::ModelSpeed::default(),
        daybreak: config::DaybreakAccess::default(),
        reasoning_effort: None,
    }
}

fn save_choice(
    fixture: &Fixture,
    run: RunId,
    pins: Vec<crate::RoutePinRecord>,
    saved: Option<crate::ModelPreference>,
) {
    save_pins(fixture, run, pins);
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    descriptor.model_preference = saved;
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

// Given: a Done root the SDK answered in, with its own chain pinned and its saved model choice
//        varied, and a model that sends a request to the SDK when it carries profile `claude`
//        (an explicit choice) or else when the run's pinned member is `claude`
// When: a follow-up is sent with the saved choice kept, or with an explicit or default update
// Then: the model is asked about the request the send will carry (the input's own choice, else
//       the saved one) and only a continuation it sends to the SDK is refused
#[tokio::test]
async fn only_a_continuation_that_goes_to_the_sdk_is_refused() {
    use crate::ModelPreferenceUpdate::{Explicit, Keep, RoleDefault};
    let cases = [
        // (pinned member of the run's chain, saved choice, update, asked profile, refused)
        (Some("claude"), None, Keep, None, true),
        (Some("other"), None, Keep, None, false),
        (Some("claude"), Some("other"), Keep, Some("other"), false),
        (Some("other"), Some("claude"), Keep, Some("claude"), true),
        (
            Some("other"),
            None,
            Explicit(Box::new(selection("claude"))),
            Some("claude"),
            true,
        ),
        (
            Some("claude"),
            None,
            Explicit(Box::new(selection("other"))),
            Some("other"),
            false,
        ),
        (Some("other"), Some("claude"), RoleDefault, None, false),
    ];
    for (pinned, saved, update, profile, refused) in cases {
        let (fixture, stub) = fixture_with(|invocation, pins| match &invocation.model_preference {
            Some(preference) => preference.profile == "claude",
            None => pins
                .iter()
                .any(|pin| pin.chain == "worker" && pin.profile == "claude"),
        });
        let run = fixture.terminal().await;
        let mut pins = sdk_answered();
        pins.extend(pinned.map(chain_pin));
        save_choice(&fixture, run, pins, saved.map(selection));

        let result = fixture.runtime.continue_goal_with_model_update(
            run,
            "again".into(),
            RunConfig::default(),
            update,
        );

        assert_eq!(
            result.is_err(),
            refused,
            "pinned {pinned:?}, saved {saved:?}: {result:?}"
        );
        if refused {
            let reason = refusal(result);
            assert!(reason.contains("Claude Agent SDK") && reason.contains("new run or thread"));
        }
        assert_eq!(
            stub.asked(),
            [Asked {
                run_id: run.to_string(),
                category: None,
                profile: profile.map(str::to_owned),
            }],
            "pinned {pinned:?}, saved {saved:?}"
        );
    }
}

// Given: a Done root the SDK answered in, and a model that sends category `on-sdk` to the SDK
// When: a follow-up carries the category `on-sdk`, and another carries a different one while the
//       run was saved with `on-sdk`
// Then: the continuation is judged with the category of the request being sent, not the saved one
#[tokio::test]
async fn the_category_of_the_request_decides_not_the_saved_one() {
    for (saved, current, refused) in [
        (None, Some("on-sdk"), true),
        (Some("on-sdk"), Some("elsewhere"), false),
        (Some("on-sdk"), None, false),
    ] {
        let (fixture, stub) =
            fixture_with(|invocation, _| invocation.category.as_deref() == Some("on-sdk"));
        let run = fixture.terminal().await;
        save_pins(&fixture, run, sdk_answered());
        let store = fixture.runtime.shared.run_store.get().unwrap();
        let mut record = store.restore_record(run).unwrap().unwrap();
        let mut descriptor: RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).unwrap();
        descriptor.category = saved.map(str::to_owned);
        record.config_json = serde_json::to_string(&descriptor).unwrap();
        fixture
            .storage
            .handle()
            .upsert_run_context(&record)
            .unwrap();

        let result = fixture.runtime.continue_goal(
            run,
            "again".into(),
            RunConfig {
                category: current.map(str::to_owned),
                ..RunConfig::default()
            },
        );

        assert_eq!(
            result.is_err(),
            refused,
            "saved {saved:?}, current {current:?}: {result:?}"
        );
        assert_eq!(
            stub.asked()
                .into_iter()
                .map(|asked| asked.category)
                .collect::<Vec<_>>(),
            [current.map(str::to_owned)]
        );
    }
}

// Given: a thread whose root finished after the SDK answered in it (or never used the SDK)
// When: a new run on the same thread and role is started, as `run --thread` does
// Then: the SDK thread is refused before an ID is registered or anything is written: a new run
//       ID would hold the history without a session; the other thread starts as before
#[tokio::test]
async fn a_new_run_on_a_finished_sdk_thread_is_refused_before_it_is_registered() {
    for (pins, answered, uses_sdk, refused) in [
        (sdk_answered(), true, true, true),
        (sdk_answered(), true, false, false),
        (vec![pin("@backend", 0, "native")], false, true, false),
    ] {
        let (fixture, stub) = fixture_with(move |_, _| uses_sdk);
        let source = fixture
            .runtime
            .delegate_chat("thread", Role::Worker, "first".into(), RunConfig::default())
            .unwrap();
        fixture.runtime.wait(source).await.unwrap();
        save_pins(&fixture, source, pins);

        let result = fixture.runtime.delegate_chat(
            "thread",
            Role::Worker,
            "second".into(),
            RunConfig::default(),
        );

        let asked = stub.asked();
        assert_eq!(asked.len(), usize::from(answered), "{asked:?}");
        if let Some(asked) = asked.first() {
            assert_ne!(asked.run_id, source.to_string(), "a new ID is asked about");
        }
        if refused {
            let reason = refusal(result);
            assert!(reason.contains("Claude Agent SDK") && reason.contains("new run or thread"));
            assert_eq!(lock_runs(&fixture.runtime.shared.runs).len(), 1);
            assert_eq!(
                fixture.runtime.latest_chat_run("thread").unwrap(),
                Some(source)
            );
        } else {
            assert_ne!(result.unwrap(), source);
        }
    }
}

fn refusal(result: Result<RunId, RuntimeError>) -> String {
    match result {
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::UnsupportedConfig(reason),
            ..
        }) => reason,
        other => panic!("expected a refused restore, got {other:?}"),
    }
}

/// Rewrites the saved record of `run` as one whose first SDK request got no adopted answer: only
/// its user input, no first-answer pin and no checkpoint, served by the SDK backend.
pub(super) fn leave_unanswered(fixture: &Fixture, run: RunId) {
    save_pins(fixture, run, vec![pin("@backend", 0, "agent-sdk")]);
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    let mut messages: Vec<providers::Message> =
        serde_json::from_str(&record.messages_json).unwrap();
    messages.retain(|message| {
        message.role != providers::Role::Assistant && !crate::sdk_finished::has_tool_result(message)
    });
    record.messages_json = serde_json::to_string(&messages).unwrap();
    record.checkpoints_json = "[]".into();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

// Given: a finished root whose first SDK request got no adopted answer, in a core whose records
//        cannot show that no session record is left (no process ledger)
// When: a follow-up is sent to it
// Then: it is judged as a finished run to be continued, so it is refused only for what its
//       records do not allow here, not as a first request that cannot be proven
#[tokio::test]
async fn an_unanswered_sdk_root_is_judged_as_a_finished_run() {
    let (fixture, _) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    leave_unanswered(&fixture, run);

    let reason = refusal(
        fixture
            .runtime
            .continue_goal(run, "again".into(), RunConfig::default()),
    );

    assert!(reason.contains("records do not allow"), "{reason}");
    assert!(!reason.contains("before its first SDK request"), "{reason}");
}

// Given: the same root
// When: it is resumed without a message and without the confirmation of a refusal
// Then: it is refused as a Continue that confirms nothing
#[tokio::test]
async fn a_resume_of_an_unanswered_sdk_root_confirms_nothing() {
    let (fixture, _) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    leave_unanswered(&fixture, run);

    let reason = refusal(fixture.runtime.resume_chat(run, RunConfig::default()));

    assert!(
        reason.contains("was not your Continue on the finished root")
            && reason.contains("Press Continue with an empty composer on the root again"),
        "{reason}"
    );
}

// Given: an unanswered root whose saved history also holds a checkpoint
// When: a follow-up is sent to it
// Then: it stays refused as a run whose first SDK request cannot be proven
#[tokio::test]
async fn an_unanswered_history_with_a_checkpoint_stays_unproven() {
    let (fixture, _) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    leave_unanswered(&fixture, run);
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    record.checkpoints_json = serde_json::to_string(&[crate::CompactionCheckpoint {
        id: "ckpt-planted".into(),
        summary: providers::Message {
            role: providers::Role::User,
            content: vec![providers::ContentBlock::Text {
                text: "summary".into(),
            }],
        },
        range: (0, 1),
        protects_history: false,
        sdk_projection: None,
    }])
    .unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();

    let reason = refusal(
        fixture
            .runtime
            .continue_goal(run, "again".into(), RunConfig::default()),
    );

    assert!(reason.contains("before its first SDK request"), "{reason}");
}

// Given: a thread whose root got no adopted answer to its first SDK request
// When: a new run on the same thread and role is started
// Then: it is still refused as a first request that cannot be proven, also under a new run ID
#[tokio::test]
async fn a_new_run_on_an_unanswered_sdk_thread_stays_refused() {
    let (fixture, _) = fixture_with(|_, _| true);
    let source = fixture
        .runtime
        .delegate_chat("thread", Role::Worker, "first".into(), RunConfig::default())
        .unwrap();
    fixture.runtime.wait(source).await.unwrap();
    leave_unanswered(&fixture, source);

    let reason = refusal(fixture.runtime.delegate_chat(
        "thread",
        Role::Worker,
        "second".into(),
        RunConfig::default(),
    ));

    assert!(reason.contains("before its first SDK request"), "{reason}");
    assert!(reason.contains("new run ID either"), "{reason}");
}

/// A root and its finished child, saved as one whose first SDK request got no adopted answer.
async fn unanswered_child(fixture: &Fixture) -> (RunId, RunId) {
    let parent = fixture.terminal().await;
    let child = fixture
        .runtime
        .spawn_reserved(
            fixture.runtime.reserve_run_id(),
            Some(parent),
            Role::Worker,
            "child",
            RunConfig::default(),
        )
        .unwrap();
    fixture.runtime.wait(child).await.unwrap();
    leave_unanswered(fixture, child);
    (parent, child)
}

// Given: a finished child whose first SDK request got no adopted answer, in a project whose
//        model is composed
// When: its parent asks whether it can be continued
// Then: it cannot, as a first request that cannot be proven
#[tokio::test]
async fn an_unanswered_sdk_child_is_not_continuable() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| true);
    let (parent, child) = unanswered_child(&fixture).await;

    assert_eq!(
        fixture.runtime.continuation_availability(parent, child),
        Err(finished::first_request_unproven(false))
    );
}

// Given: the same child in a project whose model is not composed yet
// When: its parent asks whether it can be continued, and it is restored for the parent's send
// Then: the read judges nothing and shows it as continuable; the send composes and refuses it
#[tokio::test]
async fn an_unanswered_sdk_child_of_an_uncomposed_project_is_judged_by_the_send() {
    host_services();
    let (mut fixture, stub) = fixture_with(|_, _| true);
    let (parent, child) = unanswered_child(&fixture).await;
    let project = tempfile::tempdir().unwrap();
    let (mut record, mut descriptor) = saved(&fixture, child);
    descriptor.project_root = Some(project.path().to_path_buf());
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    fixture.runtime = fixture
        .runtime
        .with_project_models(Arc::new(move |_| Some(stub.clone() as Arc<dyn AgentModel>)));

    assert_eq!(
        fixture.runtime.continuation_availability(parent, child),
        Ok(())
    );
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(child).unwrap().unwrap();
    let sent = fixture
        .runtime
        .renew_child(
            &bundle,
            &descriptor,
            crate::runtime::child_renewal::ChildEntry::ParentSend,
        )
        .map(|(_, basis, _)| basis);
    assert!(
        matches!(
            &sent,
            Err(RuntimeError::RunRestoreFailed {
                reason: RunRestoreFailure::UnsupportedConfig(reason),
                ..
            }) if *reason == finished::first_request_unproven(false)
        ),
        "{sent:?}"
    );
}

/// The saved record of `run` and its descriptor.
pub(super) fn saved(
    fixture: &Fixture,
    run: RunId,
) -> (storage::RunContextRecord, RunRestoreDescriptor) {
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let record = store.restore_record(run).unwrap().unwrap();
    let descriptor = serde_json::from_str(&record.config_json).unwrap();
    (record, descriptor)
}

/// What `entry` makes of the finished root `run`, or why it is refused.
fn judged(fixture: &Fixture, run: RunId, entry: FinishedEntry) -> Result<Basis, String> {
    let (record, descriptor) = saved(fixture, run);
    let route = SdkRoute {
        category: None,
        preference: None,
        review_basis: None,
        project_root: None,
    };
    match fixture
        .runtime
        .finished_root_basis(&record, &descriptor, &route, entry, None)
    {
        Ok(RootContinuation::Finished { basis, .. }) => Ok(basis),
        Ok(other) => panic!("not a finished continuation: {other:?}"),
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::UnsupportedConfig(reason),
            ..
        }) => Err(reason),
        Err(other) => panic!("unexpected refusal: {other:?}"),
    }
}

const fn resume(refusal: Option<u64>, confirms: bool) -> FinishedEntry {
    FinishedEntry::Resume { refusal, confirms }
}

/// Every resume there is: with and without the refusal it observed, and whether it is the
/// user's own, not deferred, Continue. A deferred or internal resume has `confirms` unset.
const RESUMES: [(Option<u64>, bool); 4] = [
    (None, true),
    (Some(7), true),
    (Some(7), false),
    (None, false),
];

pub(super) fn intent_file(run: RunId) -> std::path::PathBuf {
    run_copy_dir(&run.to_string()).unwrap().join("intent.json")
}

/// Writes a mark of `run` holding `input`, staged when `staged` is set.
pub(super) fn write_mark(run: RunId, staged: bool, input: AcceptedInput) {
    std::fs::create_dir_all(run_copy_dir(&run.to_string()).unwrap()).unwrap();
    write_finished_mark_for_tests(
        &run.to_string(),
        staged.then_some(("boundary-planted", "ckpt-planted")),
        input,
    )
    .unwrap();
}

/// Sets one field of the saved mark, which the test writer leaves unset.
pub(super) fn set_mark_field(run: RunId, field: &str, value: serde_json::Value) {
    let path = intent_file(run);
    let mut mark: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    mark["finished"][field] = value;
    std::fs::write(path, serde_json::to_vec(&mark).unwrap()).unwrap();
}

// Given: a finished root the SDK answered, in a core that installed its process services
// When: each entry asks what it goes on as: with no mark or a pending one, over a started
//       continuation, over one already redone, and while the end of the run is being released
// Then: only the user's own Continue continues it with the host's input, and only where no
//       refusal is observed and no continuation was started; the other entries are as before
#[tokio::test]
async fn only_the_users_own_continue_continues_a_finished_sdk_root_without_a_message() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    save_pins(&fixture, run, sdk_answered());
    let unconfirmed = || Err(finished::UNCONFIRMED_CONTINUE.to_owned());
    let blocked = || Err(finished::BLOCKED.to_owned());
    let planted = || AcceptedInput {
        prompt_id: "prompt-planted".into(),
        position: 2,
        text_digest: AcceptedInput::digest_of("carry on"),
    };

    for pending in [false, true] {
        if pending {
            write_mark(run, false, planted());
        }
        assert_eq!(
            judged(&fixture, run, resume(None, true)),
            Ok(Basis::Continue)
        );
        for confirms in [true, false] {
            assert_eq!(
                judged(&fixture, run, resume(Some(7), confirms)),
                Ok(Basis::Confirmed(7))
            );
        }
        assert_eq!(judged(&fixture, run, resume(None, false)), unconfirmed());
        assert_eq!(
            judged(&fixture, run, FinishedEntry::Input),
            Ok(Basis::Input)
        );
        assert_eq!(judged(&fixture, run, FinishedEntry::Wake), blocked());
        assert_eq!(judged(&fixture, run, FinishedEntry::Delivery), blocked());
    }

    write_mark(run, true, planted());
    for (refusal, confirms) in RESUMES {
        let expected = if confirms {
            Ok(Basis::Redo)
        } else {
            Err(finished::STAGED_REFUSED.to_owned())
        };
        assert_eq!(judged(&fixture, run, resume(refusal, confirms)), expected);
    }

    set_mark_field(run, "redo_of", serde_json::json!("boundary-first"));
    for (refusal, confirms) in RESUMES {
        let reason = judged(&fixture, run, resume(refusal, confirms)).unwrap_err();
        assert!(reason.contains("already started again once"), "{reason}");
    }

    let id = run.to_string();
    let _end = hold_run_end_for_tests(&id);
    for (refusal, confirms) in RESUMES {
        assert_eq!(
            judged(&fixture, run, resume(refusal, confirms)),
            Err(finished::RELEASING.to_owned())
        );
    }
}

// Given: a Continue made while an SDK-answered root's graceful Stop is under way, with no stop
//        refusal observed, so that it is deferred to the terminal snapshot
// When: the deferred resume runs on the then finished root
// Then: it keeps its earlier meaning: it is refused as confirming nothing, and no input is
//       recorded or marked
#[tokio::test]
async fn a_continue_deferred_by_a_stop_records_no_input() {
    host_services();
    let (fixture, stub) = fixture_with(|_, _| true);
    *stub.pins.lock().unwrap() = sdk_answered();
    let runtime = &fixture.runtime;
    let mut events = runtime.shared.bus.subscribe();
    let run = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "original request".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    wait_for_waiting(runtime, run).await;
    // No await between Stop and the Continue: this executor cannot finish the run between.
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    let observation = runtime.observe_chat_resume(run).confirming_stop();
    runtime
        .resume_chat_observed(run, RunConfig::default(), observation)
        .unwrap();

    let detail = loop {
        if let event_bus::EventKind::Diagnostic(diagnostic) = events.recv().await.unwrap().kind
            && diagnostic.code == "chat_resume_failed"
        {
            break diagnostic.detail;
        }
    };

    assert!(detail.contains("was not your Continue"), "{detail}");
    let (record, _) = saved(&fixture, run);
    assert!(!record.messages_json.contains("[Continue]"));
    assert!(matches!(pending_of(&run.to_string()), Ok(None)));
}

/// A finished chat run whose last message of the user carries the form of a Continue input:
/// the fixed text under a client ID with the host's prefix. With it, the input as a mark would
/// hold it.
async fn typed_continue_input(fixture: &Fixture) -> (RunId, AcceptedInput) {
    let runtime = &fixture.runtime;
    let run = fixture.terminal().await;
    runtime
        .continue_goal(
            run,
            finished::CONTINUE_INPUT.into(),
            RunConfig {
                initial_prompt_id: Some("continue-input:typed".into()),
                ..Default::default()
            },
        )
        .unwrap();
    wait_for_waiting(runtime, run).await;
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    runtime.wait(run).await.unwrap();
    let restored = typed_history(fixture, run);
    let input = AcceptedInput {
        prompt_id: "continue-input:typed".into(),
        position: crate::restore::conversation_len(&restored.messages) - 1,
        text_digest: AcceptedInput::digest_of(finished::CONTINUE_INPUT),
    };
    (run, input)
}

/// What a restore of that run reads, ending at the typed input, as if it got no answer.
fn typed_history(fixture: &Fixture, run: RunId) -> crate::restore::RestoredState {
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(run).unwrap().unwrap();
    let mut restored = crate::restore::RestoredState::for_conversation_bundle(&bundle).unwrap();
    let raw = restored
        .messages
        .iter()
        .rposition(|message| {
            matches!(message.content.as_slice(),
                [providers::ContentBlock::Text { text }] if text == finished::CONTINUE_INPUT)
        })
        .expect("the typed input is saved");
    restored.messages.truncate(raw + 1);
    restored
}

/// `restored` with the message at its end marked as generated by the host.
fn generated_at_end(mut restored: crate::restore::RestoredState) -> crate::restore::RestoredState {
    let at = restored.messages.len() - 1;
    restored.provenance.generated_since(&restored.messages, at);
    restored
}

// Given: a message with the prefix and the text of the Continue input, which the host holds as
//        the user's: in its host inputs, with a receipt and as native input
// When: each of the proof's conditions is taken away, one at a time and together
// Then: it is the host's Continue input only when it is in no host input, has no receipt, is
//       where it was accepted with the fixed text, and is not proven native
#[tokio::test]
async fn the_continue_input_is_proven_by_all_of_its_conditions_together() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| false);
    let (run, typed) = typed_continue_input(&fixture).await;
    let history = || typed_history(&fixture, run);
    let restored = history();
    let end = restored.messages.len() - 1;
    assert_eq!(
        restored
            .provenance
            .is_native_input(&restored.messages, end, 0),
        Some(true)
    );
    assert!(restored.host_inputs.contains(&typed.prompt_id));
    let proven = |restored: &crate::restore::RestoredState, input: &AcceptedInput| {
        fixture
            .runtime
            .continue_input_proven(restored, input, end)
            .unwrap()
    };
    assert!(!proven(&restored, &typed), "a message of the user");

    // An ID with no receipt, so that each other condition can stand alone.
    let unheld = AcceptedInput {
        prompt_id: "continue-input:host".into(),
        ..typed.clone()
    };
    let mut generated = generated_at_end(history());
    generated.host_inputs.clear();
    assert!(proven(&generated, &unheld), "all five hold");

    assert!(!proven(&generated, &typed), "it has a receipt");
    let mut in_host_inputs = generated_at_end(history());
    in_host_inputs.host_inputs.clear();
    in_host_inputs.host_inputs.push(unheld.prompt_id.clone());
    assert!(!proven(&in_host_inputs, &unheld), "it is a host input");
    let mut native = history();
    native.host_inputs.clear();
    assert!(!proven(&native, &unheld), "it is native");
    let other_prefix = AcceptedInput {
        prompt_id: "prompt-host".into(),
        ..unheld.clone()
    };
    assert!(!proven(&generated, &other_prefix));
    let other_text = AcceptedInput {
        text_digest: AcceptedInput::digest_of("carry on"),
        ..unheld.clone()
    };
    assert!(!proven(&generated, &other_text));
    let other_place = AcceptedInput {
        position: unheld.position - 1,
        ..unheld.clone()
    };
    assert!(!proven(&generated, &other_place));

    let mut unknown = history();
    unknown.host_inputs.clear();
    unknown.provenance = crate::restore::provenance::ConversationProvenance::unknown();
    assert!(proven(&unknown, &unheld), "unknown provenance is allowed");
}

/// What `basis` plans for `run` over `restored`, given the host's fixed input.
fn planned(
    fixture: &Fixture,
    run: RunId,
    basis: Basis,
    restored: &crate::restore::RestoredState,
) -> Result<crate::sdk_finished::FinishedPlan, String> {
    let (record, mut descriptor) = saved(fixture, run);
    descriptor.route_pins = sdk_answered();
    let accepted = (basis == Basis::Continue).then_some(super::super::finished::Accepted {
        prompt_id: "continue-input:issued",
        text: finished::CONTINUE_INPUT,
    });
    fixture
        .runtime
        .finished_plan(basis, false, &record, &descriptor, restored, accepted)
        .map_err(|error| error.to_string())
}

// Given: a finished root whose mark holds a message with the form of the Continue input
// When: a Continue, a confirmation of its refusal and the redo of a staged mark look at it
// Then: Continue adds its own input instead of taking that one up; the confirmation and the
//       redo accept it by its host input, and refuse it once that and its receipt are gone and
//       it is left as native input
#[tokio::test]
async fn a_typed_message_is_accepted_only_as_the_message_it_is() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| false);
    let (run, typed) = typed_continue_input(&fixture).await;
    let restored = typed_history(&fixture, run);
    let mut no_host_input = typed_history(&fixture, run);
    no_host_input.host_inputs.clear();

    write_mark(run, false, typed.clone());
    let plan = planned(&fixture, run, Basis::Continue, &restored).unwrap();
    assert_eq!(plan.continue_input, Some(ContinueInput::Append));
    let held = pending_of(&run.to_string()).unwrap().unwrap().input;
    assert_eq!(held.prompt_id, "continue-input:issued");

    let confirm = |restored: &crate::restore::RestoredState| {
        write_mark(run, false, typed.clone());
        let refusal = refuse_stop_for_tests(&run.to_string());
        set_mark_field(run, "refusal", serde_json::json!(refusal));
        planned(&fixture, run, Basis::Confirmed(refusal), restored)
    };
    confirm(&restored).expect("accepted by its host input");
    write_mark(run, true, typed.clone());
    planned(&fixture, run, Basis::Redo, &restored).expect("accepted by its host input");
    // With its receipt gone as well, only its native provenance tells it from the host's.
    delete_receipt(&fixture, &typed.prompt_id);
    let reason = confirm(&no_host_input).unwrap_err();
    assert!(reason.contains("was not your Continue"), "{reason}");

    write_mark(run, true, typed.clone());
    let reason = planned(&fixture, run, Basis::Redo, &no_host_input).unwrap_err();
    assert!(reason.contains("not where it was accepted"), "{reason}");
}

// Given: a pending mark with the form of the Continue input, and a store that cannot read
//        receipts
// When: the user's Continue looks at it
// Then: it is refused and the mark is left as it was: no second input is added on a guess
#[tokio::test]
async fn unreadable_receipts_refuse_a_continue_and_leave_the_mark() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| false);
    let (run, typed) = typed_continue_input(&fixture).await;
    let mut restored = typed_history(&fixture, run);
    restored.host_inputs.clear();
    write_mark(run, false, typed);
    let marked = std::fs::read(intent_file(run)).unwrap();
    let (record, mut descriptor) = saved(&fixture, run);
    descriptor.route_pins = sdk_answered();
    fixture.storage.close();

    let reason = fixture
        .runtime
        .finished_plan(
            Basis::Continue,
            false,
            &record,
            &descriptor,
            &restored,
            Some(super::super::finished::Accepted {
                prompt_id: "continue-input:issued",
                text: finished::CONTINUE_INPUT,
            }),
        )
        .unwrap_err()
        .to_string();

    assert!(reason.contains("input receipts cannot be read"), "{reason}");
    assert_eq!(std::fs::read(intent_file(run)).unwrap(), marked);
}

// Given: the history of a finished run as a restore reads it
// When: the fixed input of a Continue is added
// Then: it is the one new message, not native input, no host input of the user, the history
//       stays replayable and the run no longer waits for input
#[tokio::test]
async fn the_continue_input_is_added_once_as_the_hosts_own() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| false);
    let run = fixture.terminal().await;
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(run).unwrap().unwrap();
    let mut restored = crate::restore::RestoredState::for_conversation_bundle(&bundle).unwrap();
    assert!(restored.turn_completed, "the saved turn is complete");
    let before = restored.messages.clone();
    let host_inputs = restored.host_inputs.clone();

    restored.append_continue_input();

    let end = before.len();
    assert_eq!(restored.messages[..end], before[..]);
    assert_eq!(restored.messages.len(), end + 1);
    assert_eq!(
        restored.messages[end].content,
        [providers::ContentBlock::Text {
            text: finished::CONTINUE_INPUT.into()
        }]
    );
    assert_eq!(restored.messages[end].role, providers::Role::User);
    assert_eq!(
        restored
            .provenance
            .is_native_input(&restored.messages, end, 0),
        Some(false)
    );
    assert!(!restored.turn_completed);
    assert_eq!(restored.host_inputs, host_inputs);
    restored
        .responses_replay
        .validate(&restored.messages, &restored.checkpoints)
        .unwrap();
}

/// Removes the receipt of `prompt_id` from the store.
fn delete_receipt(fixture: &Fixture, prompt_id: &str) {
    let deleted = rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3"))
        .unwrap()
        .execute(
            "DELETE FROM host_input_receipts WHERE prompt_id = ?1",
            [prompt_id],
        )
        .unwrap();
    assert_eq!(deleted, 1, "the typed message had a receipt");
}

// Given: a finished cloud root the SDK answered in, with an interrupted environment call
// When: its user presses Continue on it
// Then: the continuation is judged on the saved history as it was read, and the saved history
//       then holds the outcome notice, the cloud recovery notice and the Continue input in
//       that order
#[cfg(unix)]
#[tokio::test]
async fn a_continue_of_a_finished_cloud_root_follows_the_recovery_notice() {
    use crate::cloud_exec::CloudInterruptionLedger;
    use crate::cloud_exec::recovery::test_hooks::FINISHED_PLAN_READ;

    host_services();
    let (fixture, _) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    let (mut record, mut descriptor) = saved(&fixture, run);
    descriptor.route_pins = sdk_answered();
    descriptor.cloud_interruptions = Some(CloudInterruptionLedger {
        run_id: run.to_string(),
        calls: std::collections::BTreeMap::from([("c1".into(), "interruption-1".into())]),
    });
    descriptor.interrupted_tool_calls = vec![crate::restore::InterruptedToolCall {
        call_id: "c1".into(),
        tool_name: "shell".into(),
        result_observed: true,
        may_have_side_effects: true,
    }];
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    let observation = fixture.runtime.observe_chat_resume(run).confirming_stop();

    fixture
        .runtime
        .resume_chat_observed(run, RunConfig::default(), observation)
        .unwrap();

    // Read before the started loop can run on this single-threaded executor.
    assert_eq!(
        FINISHED_PLAN_READ.with(|read| read.borrow_mut().take()),
        Some(record.messages_json.clone())
    );
    let (now, _) = saved(&fixture, run);
    let messages: Vec<providers::Message> = serde_json::from_str(&now.messages_json).unwrap();
    let held: Vec<providers::Message> = serde_json::from_str(&record.messages_json).unwrap();
    let added: Vec<&str> = messages[held.len()..]
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            providers::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let [outcome, cloud, input] = added[..] else {
        panic!("{added:?}");
    };
    assert!(outcome.starts_with("[Runtime tool error: ToolExecutionOutcomeUnknown]"));
    assert!(
        cloud.starts_with("[Runtime notice: CloudToolRecovery]"),
        "{cloud}"
    );
    assert_eq!(input, finished::CONTINUE_INPUT);
}
