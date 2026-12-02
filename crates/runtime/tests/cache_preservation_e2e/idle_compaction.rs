//! Idle compaction on the OpenAI-shaped wires, through the real routing factory and the
//! HTTP/SSE mock: Chat Completions, the Responses API and the Codex backend (Codex only
//! with an explicit delay, and then with the same-model text summary, never the opaque one).
use super::*;
use runtime::idle_compaction::{ManualArchive, ManualIdleClock, ThreadArchive};
use std::time::Duration;

const SUMMARY: &str = "Idle wire checkpoint: goal kept.";
const THREAD: &str = "idle-wire-thread";

fn long(label: &str) -> String {
    format!("{label} analysis that may be summarized. ").repeat(60)
}

fn is_idle_instruction(body: &Value) -> bool {
    let text = body.to_string();
    text.contains("one-off request to write a continuation checkpoint")
}

// Given: a conversation on the wire whose idle delay is set explicitly
// When: its cache end passes while it waits, and the next question follows
// Then: the summary is the last request's input plus one instruction and is served from
// its prefix; only the following request replaces the history, once; an opaque native
// compaction is never requested
async fn idle_summary_keeps_the_prefix_on(wire: Wire) {
    let mut harness = harness_with_model(
        wire,
        MODEL,
        vec![
            read_response(0),
            text_response(&long("First")),
            read_response(1),
            text_response(&long("Second")),
            text_response(SUMMARY),
            text_response("Third answer"),
            text_response("Fourth answer"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.75,
        |config| {
            config.compaction.summarizer = config::SummarizerKind::Model;
            config.compaction.max_summary_bytes = 8_192;
            config.compaction.idle.enabled = true;
            config.compaction.idle.threshold_percent = 1;
            config.compaction.idle.providers.insert(
                "local".into(),
                config::IdleProviderConfig {
                    delay: config::IdleDelay::Minutes(4),
                    ..Default::default()
                },
            );
        },
    );
    let review_storage = support::ReviewStorage::new();
    review_storage.attach(&harness.runtime);
    let clock = ManualIdleClock::new();
    harness.runtime = harness.runtime.clone().with_idle_clock(clock.clone());
    let archive = ManualArchive::new();
    archive.set(THREAD, ThreadArchive::Active);
    harness.runtime.set_thread_archive_authority(archive);
    let run = harness.runtime.reserve_run_id();
    harness.runtime.bind_thread_root(THREAD, run).unwrap();
    harness
        .runtime
        .spawn_reserved(
            run,
            None,
            Role::Worker,
            "Preserve this original goal",
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut events = through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
    harness
        .runtime
        .send_message(run, "Second question".into())
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
    clock.wait_for_sleepers(1).await;
    clock.advance(Duration::from_secs(4 * 60));
    loop {
        let event = harness.receiver.recv().await.unwrap();
        let compacted = matches!(
            &event.kind,
            EventKind::Compaction(CompactionEvent::Compacted { .. })
        );
        events.push(event);
        if compacted {
            break;
        }
    }
    harness
        .runtime
        .send_message(run, "Third question".into())
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
    harness
        .runtime
        .send_message(run, "Fourth question".into())
        .unwrap();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);

    let requests: Vec<Value> = harness
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| request.body)
        .collect();
    assert!(
        !requests.iter().any(is_compaction_trigger_request),
        "an idle compaction never asks the provider for an opaque compaction"
    );
    assert_eq!(requests.len(), 7, "A is 4th, then S, B and C");
    assert_eq!(harness.mock.remaining_scripts(), 0);
    let protocol = wire.protocol();
    let (a, s, b, c) = (&requests[3], &requests[4], &requests[5], &requests[6]);
    assert!(is_idle_instruction(s) && !is_idle_instruction(a) && !is_idle_instruction(b));
    assert_append_only(protocol, a, s).unwrap();
    assert_summary_appends_only_the_answer_and_the_instruction(wire, a, s);
    let checkpoint = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::Compaction(CompactionEvent::Compacted {
                checkpoint_id,
                reason,
                ..
            }) => {
                assert!(matches!(reason, CompactionReason::Idle { .. }));
                Some(checkpoint_id.clone())
            }
            _ => None,
        })
        .expect("one idle compaction");
    assert_compaction_transition(protocol, a, b, &checkpoint).unwrap();
    assert!(!is_idle_instruction(b));
    // The history was replaced once: the next request builds on B's new prefix.
    assert_append_only(protocol, b, c).unwrap();
    assert!(!is_idle_instruction(c));

    // Cache accounting of the real requests: S rides on all of A's input.
    let completed: Vec<(u64, u64)> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                run_id: Some(id),
                ..
            }) if id == &run.to_string() => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 7, "{completed:?}");
    assert!(
        completed[4].1 >= completed[3].0,
        "the summary reuses the whole prefix of the last request: {completed:?}"
    );
    assert!(
        completed[6].1 >= completed[5].0,
        "the request after the replacement reuses the whole new prefix: {completed:?}"
    );
    // The idle commit is a recorded boundary: only the request after the replacement is
    // explained by it, the summary request and the follow-up are ordinary appends.
    let diagnoses: Vec<_> = support::agent_diagnoses(&events)
        .into_iter()
        .map(|diagnosis| diagnosis.expect("every Agent request is diagnosed"))
        .collect();
    let explained: Vec<_> = diagnoses
        .iter()
        .enumerate()
        .filter(|(_, diagnosis)| diagnosis.outcome == event_bus::CacheInputOutcome::Expected)
        .collect();
    assert_eq!(explained.len(), 1, "{diagnoses:?}");
    let (at, replaced) = explained[0];
    assert_eq!(replaced.boundaries, [event_bus::CacheBoundary::Compaction]);
    assert_eq!(replaced.changed, [event_bus::CacheInputComponent::History]);
    assert_eq!(
        diagnoses[at + 1].outcome,
        event_bus::CacheInputOutcome::Stable
    );
    support::assert_no_unexpected_input(&events);
}

/// S is A plus exactly two items: the final answer and the summary instruction, in order.
fn assert_summary_appends_only_the_answer_and_the_instruction(wire: Wire, a: &Value, s: &Value) {
    let key = match wire {
        Wire::ChatCompletions => "messages",
        Wire::Responses | Wire::Codex => "input",
    };
    let (a, s) = (a[key].as_array().unwrap(), s[key].as_array().unwrap());
    assert_eq!(
        s.len(),
        a.len() + 2,
        "S adds the answer and the instruction only"
    );
    assert_eq!(&s[..a.len()], a.as_slice());
    let answer = s[a.len()].to_string();
    assert!(
        answer.contains("assistant") && answer.contains("Second analysis that may be summarized")
    );
    let instruction = s[a.len() + 1].to_string();
    assert!(instruction.contains("user") && is_idle_instruction(&s[a.len() + 1]));
}

#[tokio::test]
async fn idle_summary_keeps_the_chat_completions_prefix() {
    idle_summary_keeps_the_prefix_on(Wire::ChatCompletions).await;
}

#[tokio::test]
async fn idle_summary_keeps_the_responses_prefix() {
    idle_summary_keeps_the_prefix_on(Wire::Responses).await;
}

#[tokio::test]
async fn idle_summary_keeps_the_codex_prefix_without_native_compaction() {
    idle_summary_keeps_the_prefix_on(Wire::Codex).await;
}

/// The id token of a second ChatGPT account (`acc-two`), logged in under the credential
/// reference the first account used.
const SECOND_ACCOUNT_ID_TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2MtdHdvIn19.signature";

/// A Codex conversation that has answered twice and now waits with a reserved idle summary.
struct WaitingCodex {
    harness: Harness,
    clock: Arc<ManualIdleClock>,
    decisions: tokio::sync::watch::Receiver<u64>,
}

async fn waiting_codex(script_tail: Vec<ScriptedResponse>) -> WaitingCodex {
    let mut script = vec![
        read_response(0),
        text_response(&long("First")),
        read_response(1),
        text_response(&long("Second")),
    ];
    script.extend(script_tail);
    let mut harness = harness_with_model(
        Wire::Codex,
        MODEL,
        script,
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.75,
        |config| {
            config.compaction.summarizer = config::SummarizerKind::Model;
            config.compaction.max_summary_bytes = 8_192;
            config.compaction.idle.enabled = true;
            config.compaction.idle.threshold_percent = 1;
            config.compaction.idle.providers.insert(
                "local".into(),
                config::IdleProviderConfig {
                    delay: config::IdleDelay::Minutes(4),
                    ..Default::default()
                },
            );
        },
    );
    let review_storage = support::ReviewStorage::new();
    review_storage.attach(&harness.runtime);
    std::mem::forget(review_storage);
    let clock = ManualIdleClock::new();
    harness.runtime = harness.runtime.clone().with_idle_clock(clock.clone());
    let decisions = harness.runtime.idle_decisions();
    let archive = ManualArchive::new();
    archive.set(THREAD, ThreadArchive::Active);
    harness.runtime.set_thread_archive_authority(archive);
    let run = harness.runtime.reserve_run_id();
    harness.runtime.bind_thread_root(THREAD, run).unwrap();
    harness
        .runtime
        .spawn_reserved(
            run,
            None,
            Role::Worker,
            "Preserve this original goal",
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
    harness
        .runtime
        .send_message(run, "Second question".into())
        .unwrap();
    through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
    clock.wait_for_sleepers(1).await;
    WaitingCodex {
        harness,
        clock,
        decisions,
    }
}

fn generation_requests(harness: &Harness) -> Vec<mock_openai::RecordedRequest> {
    harness
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == harness.wire.path())
        .collect()
}

// Given: a Codex conversation waiting with a reserved idle summary
// When: the same keyring reference is logged in again as another account, the model is
// reloaded, and the cache end passes
// Then: no request reaches the provider with either account, and nothing is compacted
#[tokio::test]
async fn a_codex_relogin_under_the_same_credential_reference_gets_no_idle_summary() {
    let mut waiting = waiting_codex(vec![text_response(SUMMARY)]).await;
    assert_eq!(generation_requests(&waiting.harness).len(), 4);
    let seen = *waiting.decisions.borrow_and_update();

    (waiting.harness.codex_relogin.as_ref().unwrap())(SECOND_ACCOUNT_ID_TOKEN);
    waiting.clock.advance(Duration::from_secs(4 * 60));
    waiting
        .decisions
        .wait_for(|decided| *decided > seen)
        .await
        .unwrap();

    let requests = generation_requests(&waiting.harness);
    assert_eq!(requests.len(), 4, "no summary request was sent");
    assert_eq!(waiting.harness.mock.remaining_scripts(), 1);
    assert!(
        requests
            .iter()
            .all(|request| request.chatgpt_account_id.as_deref() == Some("acc")),
        "nothing went out as the new account"
    );
    while let Ok(Ok(event)) =
        tokio::time::timeout(Duration::ZERO, waiting.harness.receiver.recv()).await
    {
        assert!(
            !matches!(
                event.kind,
                EventKind::Compaction(CompactionEvent::Compacted { .. })
            ),
            "nothing was compacted"
        );
    }
}

// Given: the same waiting Codex conversation
// When: the model is reloaded with the very same account and the cache end passes
// Then: the idle summary is sent and compacts, as without a reload
#[tokio::test]
async fn a_codex_reload_of_the_same_account_still_compacts() {
    let mut waiting = waiting_codex(vec![text_response(SUMMARY)]).await;

    (waiting.harness.codex_relogin.as_ref().unwrap())(CODEX_ID_TOKEN);
    waiting.clock.advance(Duration::from_secs(4 * 60));
    loop {
        let event = waiting.harness.receiver.recv().await.unwrap();
        if matches!(
            event.kind,
            EventKind::Compaction(CompactionEvent::Compacted { .. })
        ) {
            break;
        }
    }

    let requests = generation_requests(&waiting.harness);
    assert_eq!(requests.len(), 5);
    assert!(is_idle_instruction(&requests[4].body));
    assert_eq!(requests[4].chatgpt_account_id.as_deref(), Some("acc"));
}
