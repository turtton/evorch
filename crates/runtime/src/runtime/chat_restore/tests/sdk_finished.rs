//! A finished run served by the Claude Agent SDK backend cannot be continued: its session ended
//! with it. Whether a continuation goes to the SDK is the model's answer for the request the
//! continuation would send (the real routing is covered in `compose/tests/continuation_sdk.rs`);
//! these tests cover what the runtime asks, with which input, and what it does with the answer.
use super::*;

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
struct RoutingStub {
    decide: Decide,
    asked: std::sync::Mutex<Vec<Asked>>,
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

fn fixture_with(
    decide: impl Fn(&crate::AgentInvocationContext, &[crate::RoutePinRecord]) -> bool
    + Send
    + Sync
    + 'static,
) -> (Fixture, Arc<RoutingStub>) {
    let stub = Arc::new(RoutingStub {
        decide: Box::new(decide),
        asked: std::sync::Mutex::default(),
    });
    (Fixture::with_model(stub.clone()), stub)
}

fn pin(chain: &str, position: usize, model: &str) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: chain.into(),
        position,
        profile: "claude".into(),
        model: model.into(),
        attributes: config::ModelAttributes::default(),
    }
}

/// The pins a run saves once the SDK backend has answered in its history.
fn sdk_answered() -> Vec<crate::RoutePinRecord> {
    vec![
        pin("@backend", 0, "agent-sdk"),
        pin("@first-sdk-end", 2, ""),
    ]
}

/// Rewrites the saved route pins of `run`, as another backend's run would have saved them.
fn save_pins(fixture: &Fixture, run: RunId, pins: Vec<crate::RoutePinRecord>) {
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
        let (_, needed) = fixture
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
fn leave_unanswered(fixture: &Fixture, run: RunId) {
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
        reason.contains("pressing Continue with an empty composer on the root"),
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

// Given: a finished child whose first SDK request got no adopted answer
// When: its parent asks whether it can be continued
// Then: it still can: the recovery of an unanswered first request changes nothing for children
#[tokio::test]
async fn an_unanswered_sdk_child_stays_continuable() {
    let (fixture, _) = fixture_with(|_, _| true);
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
    leave_unanswered(&fixture, child);

    fixture
        .runtime
        .continuation_availability(parent, child)
        .unwrap();
}
