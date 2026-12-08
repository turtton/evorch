//! The rehearsal of the harness against a scripted backend (P2-HARNESS): every stop rule is
//! injected one at a time and what is counted is what the backend received afterwards. Whatever
//! the harness decided, a call that was not made is a call the backend never saw.

use std::{
    collections::{HashMap, VecDeque},
    os::unix::fs::PermissionsExt,
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;

use crate::{
    ChatRequest, ContentBlock, Message, ProviderError, Role,
    provider::claude_agent_sdk::{ModelUsageSeen, SdkSignal},
};

use super::{
    budget::WINDOW,
    driver::{CallOutput, Done, Driver},
    fixture::{self, PRIMARY, REPEAT},
    plan::{Ending, Harness, Pace, Report, Start, StartRefusal},
    stop::StopReason,
};

const MODEL: &str = "claude-sonnet-4-6";

/// What one scripted call does. Anything not scripted is an arrival that the test did not expect.
#[derive(Clone)]
struct Reply {
    total: u64,
    read: u64,
    /// `None` answers with the session's own marker (the right answer).
    answer: Option<String>,
    error: Option<ProviderError>,
    drop_creation: bool,
    extra_signals: Vec<SdkSignal>,
    host_total: Option<u64>,
    asks_for_tool: bool,
    output: u64,
    extra_model_tokens: u64,
}

fn ok(total: u64, read: u64) -> Reply {
    Reply {
        total,
        read,
        answer: None,
        error: None,
        drop_creation: false,
        extra_signals: Vec::new(),
        host_total: None,
        asks_for_tool: false,
        output: 4,
        extra_model_tokens: 0,
    }
}

fn fails(error: ProviderError) -> Reply {
    Reply {
        error: Some(error),
        ..ok(0, 0)
    }
}

struct Scripted {
    replies: Mutex<VecDeque<Reply>>,
    arrivals: AtomicU32,
    /// Every request the backend received: run and number of messages.
    seen: Mutex<Vec<(String, usize)>>,
    cumulative: Mutex<HashMap<String, u64>>,
    /// Added to the instructions of every request.
    padding: usize,
    signals: bool,
}

impl Scripted {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            arrivals: AtomicU32::new(0),
            seen: Mutex::new(Vec::new()),
            cumulative: Mutex::new(HashMap::new()),
            padding: 0,
            signals: true,
        }
    }

    fn arrivals(&self) -> u32 {
        self.arrivals.load(Ordering::SeqCst)
    }
}

fn text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[async_trait]
impl Driver for Scripted {
    fn request(&self, run_id: &str, conversation: &[Message]) -> ChatRequest {
        let mut messages = vec![Message {
            role: Role::System,
            content: vec![ContentBlock::Text {
                text: "x".repeat(200 + self.padding),
            }],
        }];
        messages.extend_from_slice(conversation);
        serde_json::from_value(serde_json::json!({
            "model": MODEL, "max_tokens": 128, "messages": messages,
            "observation": {"run_id": run_id}
        }))
        .unwrap()
    }

    fn reports_signals(&self) -> bool {
        self.signals
    }

    fn model(&self) -> &str {
        MODEL
    }

    async fn send(&self, request: &ChatRequest) -> CallOutput {
        self.arrivals.fetch_add(1, Ordering::SeqCst);
        let run = request.observation.as_ref().unwrap().run_id.clone();
        self.seen
            .lock()
            .unwrap()
            .push((run.clone(), request.messages.len()));
        let Some(reply) = self.replies.lock().unwrap().pop_front() else {
            return CallOutput {
                result: Err(ProviderError::Http {
                    status: 599,
                    body: "an arrival nobody scripted".into(),
                }),
                signals: Vec::new(),
                signals_lost: false,
                first_delta: None,
                total: Duration::from_millis(1),
            };
        };
        if let Some(error) = reply.error {
            return CallOutput {
                result: Err(error),
                signals: Vec::new(),
                signals_lost: false,
                first_delta: None,
                total: Duration::from_millis(1),
            };
        }
        // The first marker line of the session: line 2 of its first message.
        let first = text(&request.messages[1]);
        let own = first.lines().nth(1).unwrap_or_default().to_owned();
        let answer = reply.answer.clone().unwrap_or(own);
        let message = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: answer.clone(),
            }],
        };
        let cumulative = {
            let mut cumulative = self.cumulative.lock().unwrap();
            let entry = cumulative.entry(run).or_default();
            *entry += reply.total + reply.extra_model_tokens;
            *entry
        };
        let mut signals = vec![
            SdkSignal::RateLimit {
                status: Some("allowed".into()),
                is_using_overage: Some(false),
                overage_in_use: None,
                overage_enabled: None,
                overage_status: None,
            },
            SdkSignal::TurnUsage {
                input_tokens: Some(reply.total - reply.read),
                output_tokens: Some(reply.output),
                cache_read_input_tokens: Some(reply.read),
                cache_creation_input_tokens: if reply.drop_creation { None } else { Some(0) },
            },
            SdkSignal::ModelUsage {
                models: Some(vec![ModelUsageSeen {
                    model: MODEL.into(),
                    input_tokens: Some(cumulative),
                    output_tokens: Some(1),
                    cache_read_input_tokens: Some(0),
                    cache_creation_input_tokens: Some(0),
                }]),
            },
        ];
        signals.extend(reply.extra_signals.clone());
        CallOutput {
            result: Ok(Done {
                text: answer,
                message,
                host_total_input: reply.host_total.unwrap_or(reply.total),
                host_cache_read: reply.read,
                host_output: reply.output,
                host_usage_reported: true,
                asks_for_tool: reply.asks_for_tool,
            }),
            signals: if self.signals { signals } else { Vec::new() },
            signals_lost: false,
            first_delta: Some(Duration::from_millis(1)),
            total: Duration::from_millis(2),
        }
    }
}

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { dir }
    }

    fn start(&self, repeat: bool, native: bool) -> Start {
        Start {
            question_id: "question-0123456789abcdef".into(),
            store: "/nonexistent/private/auth".into(),
            expected_account: "acct-0123456789abcdef0123456789abcdef".into(),
            sheet_dir: self.dir.path().to_path_buf(),
            window: WINDOW,
            native,
            repeat,
            extra_usage_off_confirmed: true,
        }
    }

    async fn run(&self, start: Start, sdk: &Scripted, native: Option<&Scripted>) -> Report {
        let armed = start.arm(&[]).unwrap();
        Harness::new(
            armed,
            sdk,
            native.map(|n| n as &dyn Driver),
            Pace {
                gap: Duration::ZERO,
            },
        )
        .run()
        .await
    }

    fn sheet(&self) -> Vec<serde_json::Value> {
        let path = self.dir.path().join("question-0123456789abcdef.jsonl");
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// Four calls of a pair that passes: A1, B1 (shared hit `shared`), A2, B2.
fn pair(total: u64, shared: u64) -> Vec<Reply> {
    vec![
        ok(total, 0),
        ok(total, shared),
        ok(total + 100, total),
        ok(total + 100, total),
    ]
}

fn parallel(total: u64) -> Vec<Reply> {
    vec![ok(total + 200, total + 100), ok(total + 200, total + 100)]
}

// Given: a pair that can be judged and passes, a passing parallel pair
// Then: six calls were made, the cache check and the parallel pair passed, nothing else was sent,
//       and the sheet has a reservation before each result and an end
#[tokio::test]
async fn a_measurement_that_passes_makes_six_calls_and_no_other() {
    let rig = Rig::new();
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let sdk = Scripted::new(replies);
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(report.ending, Ending::Completed);
    assert_eq!(sdk.arrivals(), 6);
    assert_eq!(report.cache_passed, Some(true));
    assert_eq!(report.parallel_passed, Some(true));
    assert_eq!(report.sdk_left, 0);
    let sheet = rig.sheet();
    let kinds: Vec<&str> = sheet
        .iter()
        .map(|r| r["record"].as_str().unwrap())
        .collect();
    assert_eq!(kinds.first(), Some(&"start"));
    assert_eq!(kinds.last(), Some(&"end"));
    // Each call's reservation is written before its result.
    for seq in 1..=6 {
        let at = |kind: &str| {
            sheet
                .iter()
                .position(|r| r["record"] == kind && r["seq"] == seq)
                .unwrap_or_else(|| panic!("{kind} {seq}"))
        };
        assert!(at("reserved") < at("result"), "{seq}");
    }
    // The first four go one at a time; the last two were reserved together.
    assert_eq!(
        sheet
            .iter()
            .filter(|r| r["record"] == "reserved" && r["slots"] == 2)
            .count(),
        2
    );
}

// Given: the fixture's two first inputs
// Then: the two sessions got their own, in their own runs, and the follow-ups kept them
#[tokio::test]
async fn the_sessions_are_independent_and_follow_the_fixture() {
    let rig = Rig::new();
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let sdk = Scripted::new(replies);
    rig.run(rig.start(false, false), &sdk, None).await;
    let seen = sdk.seen.lock().unwrap().clone();
    let runs: Vec<&str> = seen.iter().map(|(run, _)| run.as_str()).collect();
    assert_eq!(
        &runs[..4],
        ["stage2-1-A", "stage2-1-B", "stage2-1-A", "stage2-1-B"]
    );
    assert_eq!(
        seen.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
        [2, 2, 4, 4, 6, 6]
    );
}

/// Runs a pair-only measurement of `replies` and returns what the backend received.
async fn arrivals_of(replies: Vec<Reply>, repeat: bool) -> (Report, u32, Rig) {
    let rig = Rig::new();
    let sdk = Scripted::new(replies);
    let report = rig.run(rig.start(repeat, false), &sdk, None).await;
    let arrivals = sdk.arrivals();
    (report, arrivals, rig)
}

// Given: a pair that cannot be judged, in each way, and no repeat allowed
// Then: only the two first calls were made; no follow-up, no parallel pair, nothing else
#[tokio::test]
async fn a_pair_that_cannot_be_judged_gets_no_follow_up() {
    let cases = [
        ("totals differ", vec![ok(5000, 0), ok(5001, 600)]),
        ("no shared hit", vec![ok(5000, 0), ok(5000, 0)]),
        ("shared hit on the line", vec![ok(5000, 0), ok(5000, 4968)]),
        (
            "first read on the line",
            vec![ok(5000, 4968), ok(5000, 600)],
        ),
    ];
    for (case, replies) in cases {
        let (report, arrivals, _) = arrivals_of(replies, false).await;
        assert_eq!(arrivals, 2, "{case}");
        assert_eq!(
            report.ending,
            Ending::Stopped(StopReason::Unjudgeable),
            "{case}"
        );
        assert!(report.unmeasured.contains(&"cache"), "{case}");
        assert_eq!(report.cache_passed, None, "{case}");
    }
}

// Given: one inequality that holds with a token to spare
// Then: the pair is judged and the follow-ups are sent and pass (the script ends after them)
#[tokio::test]
async fn a_pair_one_token_inside_the_inequalities_is_judged() {
    let mut replies = vec![ok(5000, 4967), ok(5000, 4967)];
    replies.extend([ok(5100, 5000), ok(5100, 5000)]);
    let (report, _, _) = arrivals_of(replies, false).await;
    assert_eq!(report.cache_passed, Some(true));
    assert_eq!(report.calls.iter().filter(|c| c.completed).count(), 4);
}

// Given: the repeat allowed and the first pair not judgeable
// When: the repeat passes
// Then: six calls were made (2 + 4), the repeat used the other markers in new sessions, and
//       the parallel pair was not measured for want of attempts
#[tokio::test]
async fn one_repeat_with_new_markers_passes_and_leaves_no_parallel_pair() {
    let mut replies = vec![ok(5000, 0), ok(5000, 0)];
    replies.extend(pair(5000, 600));
    let rig = Rig::new();
    let sdk = Scripted::new(replies);
    let report = rig.run(rig.start(true, false), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 6);
    assert_eq!(report.cache_passed, Some(true));
    assert!(report.unmeasured.contains(&"parallel"));
    assert_eq!(report.parallel_passed, None);
    assert_eq!(report.sdk_left, 0);
    let runs: Vec<String> = sdk
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(r, _)| r.clone())
        .collect();
    assert_eq!(runs[2], "stage2-2-A", "new sessions for the repeat");
    assert_eq!(report.ending, Ending::Completed);
}

// Given: the repeat allowed and both pairs not judgeable
// Then: four calls were made and the measurement ended; a second repeat started nothing
#[tokio::test]
async fn a_second_unjudgeable_pair_ends_everything_and_launches_nothing() {
    let replies = vec![
        ok(5000, 0),
        ok(5000, 0),
        ok(5000, 0),
        ok(5000, 0),
        ok(5000, 0),
        ok(5000, 0),
    ];
    let (report, arrivals, _) = arrivals_of(replies, true).await;
    assert_eq!(arrivals, 4);
    assert_eq!(report.ending, Ending::Stopped(StopReason::UnjudgeableTwice));
    assert_eq!(report.sdk_left, 2);
}

// Given: the repeat permitted but a first pair that failed a stop condition, a short follow-up,
//        and a failed follow-up
// Then: no repeat and nothing after: the counts are exactly those sent so far
#[tokio::test]
async fn nothing_is_repeated_after_a_stop_or_a_failed_follow_up() {
    let cases: Vec<(&str, Vec<Reply>, u32, StopReason)> = vec![
        (
            "429 on A1",
            vec![fails(ProviderError::RateLimited { retry_after: None })],
            1,
            StopReason::RateLimited,
        ),
        (
            "unknown outcome on B1",
            vec![ok(5000, 0), fails(ProviderError::Timeout)],
            2,
            StopReason::Failed(None),
        ),
        (
            "429 on A2",
            vec![
                ok(5000, 0),
                ok(5000, 600),
                fails(ProviderError::RateLimited { retry_after: None }),
            ],
            3,
            StopReason::RateLimited,
        ),
        (
            "read short by one token on A2",
            vec![ok(5000, 0), ok(5000, 600), ok(5100, 4967)],
            3,
            StopReason::CacheFailed,
        ),
        (
            "read short by one token on B2",
            vec![ok(5000, 0), ok(5000, 600), ok(5100, 5000), ok(5100, 4967)],
            4,
            StopReason::CacheFailed,
        ),
    ];
    for (case, replies, arrivals, reason) in cases {
        let (report, sent, _) = arrivals_of(replies, true).await;
        assert_eq!(sent, arrivals, "{case}");
        assert_eq!(report.ending, Ending::Stopped(reason), "{case}");
    }
}

// Given: A2 answers with B's marker (the sessions are crossed)
// Then: it fails at once, B2 is not sent
#[tokio::test]
async fn a_crossed_answer_ends_the_measurement_before_the_other_follow_up() {
    let mut crossed = ok(5100, 5000);
    crossed.answer = Some(PRIMARY.y.to_owned());
    let (report, arrivals, _) = arrivals_of(vec![ok(5000, 0), ok(5000, 600), crossed], true).await;
    assert_eq!(arrivals, 3);
    assert_eq!(report.ending, Ending::Stopped(StopReason::CacheFailed));
}

// Given: a request over the input byte limit
// Then: nothing is sent
#[tokio::test]
async fn a_request_over_the_byte_limit_is_not_sent() {
    let rig = Rig::new();
    let mut sdk = Scripted::new(pair(5000, 600));
    sdk.padding = fixture::MAX_HOST_INPUT_BYTES;
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 0);
    assert_eq!(report.ending, Ending::Stopped(StopReason::InputBytesOver));
}

// Given: each way a call can show a stop condition after it was made
// Then: the measurement ends there, and nothing was sent after the call that showed it
#[tokio::test]
async fn each_stop_condition_ends_the_measurement_at_the_call_that_showed_it() {
    let overage = |field: &str| {
        let mut reply = ok(5000, 0);
        reply.extra_signals = vec![SdkSignal::RateLimit {
            status: Some("allowed".into()),
            is_using_overage: (field == "using").then_some(true),
            overage_in_use: (field == "in_use").then_some(true),
            overage_enabled: (field == "enabled").then_some(true),
            overage_status: (field == "status").then(|| "allowed_warning".to_owned()),
        }];
        // The first window of the call (clean) comes first; the stop is on the later one.
        reply
    };
    let mut missing = ok(5000, 0);
    missing.drop_creation = true;
    let mut mismatch = ok(5000, 0);
    mismatch.host_total = Some(4999);
    let mut tool = ok(5000, 0);
    tool.asks_for_tool = true;
    let mut long = ok(5000, 0);
    long.output = 129;
    let mut auxiliary = ok(5000, 0);
    auxiliary.extra_model_tokens = 700;
    let mut retry = ok(5000, 0);
    retry.extra_signals = vec![SdkSignal::ApiRetry {
        attempt: Some(1),
        max_retries: Some(2),
        error_status: Some(529),
    }];
    let mut other_model = ok(5000, 0);
    other_model.extra_signals = vec![SdkSignal::ModelUsage {
        models: Some(vec![ModelUsageSeen {
            model: "claude-haiku-4-5".into(),
            input_tokens: Some(1),
            output_tokens: Some(1),
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
        }]),
    }];
    let cases: Vec<(&str, Reply, StopReason)> = vec![
        (
            "is_using_overage",
            overage("using"),
            StopReason::Overage("is_using_overage"),
        ),
        (
            "overage_in_use",
            overage("in_use"),
            StopReason::Overage("overage_in_use"),
        ),
        (
            "overage_enabled",
            overage("enabled"),
            StopReason::Overage("overage_enabled"),
        ),
        (
            "overage_status",
            overage("status"),
            StopReason::Overage("overage_status"),
        ),
        (
            "a missing count",
            missing,
            StopReason::UsageMissing(vec!["cache_creation_input_tokens"]),
        ),
        (
            "a host total that differs",
            mismatch,
            StopReason::UsageMismatch,
        ),
        ("a tool call", tool, StopReason::UnexpectedToolCall),
        ("output over the limit", long, StopReason::OutputOverLimit),
        (
            "an auxiliary inference",
            auxiliary,
            StopReason::AuxiliaryInference,
        ),
        ("a retry notice", retry, StopReason::RetryAnnounced),
        ("another model", other_model, StopReason::UnexpectedModel),
        (
            "the per-call input line",
            ok(24_576, 0),
            StopReason::InputLine,
        ),
        (
            "a refused credential",
            fails(ProviderError::Http {
                status: 401,
                body: String::new(),
            }),
            StopReason::Unauthorized,
        ),
    ];
    for (case, reply, reason) in cases {
        let (report, arrivals, _) = arrivals_of(vec![reply, ok(5000, 600)], true).await;
        assert_eq!(arrivals, 1, "{case}");
        assert_eq!(report.ending, Ending::Stopped(reason), "{case}");
    }
}

// Given: a refused credential
// Then: the CLI's own resends are charged to the attempts (three arrivals for the one send)
#[tokio::test]
async fn a_refused_credential_is_charged_its_three_arrivals() {
    let (report, arrivals, _) = arrivals_of(
        vec![fails(ProviderError::Http {
            status: 401,
            body: String::new(),
        })],
        true,
    )
    .await;
    assert_eq!(arrivals, 1);
    assert_eq!(report.sdk_left, 3, "6 - 1 sent - 2 resends");
}

// Given: a call whose outcome is not known
// Then: it is written to the sheet as unknown and stays reserved
#[tokio::test]
async fn an_unknown_outcome_stays_in_the_sheet_and_the_denominator() {
    let (report, _, rig) =
        arrivals_of(vec![ok(5000, 0), fails(ProviderError::Timeout)], true).await;
    assert_eq!(report.sdk_left, 4);
    let results: Vec<_> = rig
        .sheet()
        .into_iter()
        .filter(|r| r["record"] == "result")
        .collect();
    assert_eq!(results[1]["outcome"], "unknown");
    assert_eq!(results.len(), 2);
}

// Given: the parallel pair with one side refused
// Then: both were sent and both are in the report; the measurement ends
#[tokio::test]
async fn a_parallel_pair_keeps_the_side_that_was_sent_in_the_denominator() {
    let mut replies = pair(5000, 600);
    replies.extend([
        ok(5200, 5100),
        fails(ProviderError::RateLimited { retry_after: None }),
    ]);
    let rig = Rig::new();
    let sdk = Scripted::new(replies);
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 6);
    assert_eq!(report.calls.len(), 6);
    assert_eq!(report.parallel_passed, Some(false));
    assert_eq!(report.ending, Ending::Stopped(StopReason::RateLimited));
}

// Given: the native comparison permitted and a native backend
// Then: C1, C2, D1, D2 follow, one after another, on the native backend only
#[tokio::test]
async fn the_native_comparison_runs_after_the_sdk_and_only_when_permitted() {
    let rig = Rig::new();
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let sdk = Scripted::new(replies);
    let mut native = Scripted::new(vec![
        ok(3000, 0),
        ok(3100, 3000),
        ok(3000, 0),
        ok(3100, 3000),
    ]);
    native.signals = false;
    let report = rig.run(rig.start(false, true), &sdk, Some(&native)).await;
    assert_eq!(sdk.arrivals(), 6);
    assert_eq!(native.arrivals(), 4);
    assert_eq!(report.ending, Ending::Completed);
    // Without the permission the native backend is never reached.
    let rig = Rig::new();
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let (sdk, native) = (Scripted::new(replies), Scripted::new(vec![ok(1, 0)]));
    let report = rig.run(rig.start(false, false), &sdk, Some(&native)).await;
    assert_eq!(native.arrivals(), 0);
    assert!(report.unmeasured.contains(&"native"));
}

// Given: a stop on the SDK side with the native comparison permitted
// Then: the native backend is never reached
#[tokio::test]
async fn a_stop_leaves_the_native_comparison_unsent() {
    let rig = Rig::new();
    let sdk = Scripted::new(vec![fails(ProviderError::RateLimited {
        retry_after: None,
    })]);
    let native = Scripted::new(vec![ok(3000, 0)]);
    rig.run(rig.start(false, true), &sdk, Some(&native)).await;
    assert_eq!(native.arrivals(), 0);
}

// Given: a start that lacks each thing it needs
// Then: it is refused before anything exists
#[test]
fn a_start_without_what_it_needs_is_refused() {
    let rig = Rig::new();
    let refused = |change: &dyn Fn(&mut Start)| {
        let mut start = rig.start(false, false);
        change(&mut start);
        start.arm(&[]).err()
    };
    assert!(matches!(
        refused(&|s| s.question_id = String::new()),
        Some(StartRefusal::NoQuestion(_))
    ));
    assert!(matches!(
        refused(&|s| s.question_id = "q-1".into()),
        Some(StartRefusal::NoQuestion(_))
    ));
    assert!(matches!(
        refused(&|s| s.store = "relative".into()),
        Some(StartRefusal::StoreNotAbsolute(_))
    ));
    assert!(matches!(
        refused(&|s| s.expected_account = "me@example.com".into()),
        Some(StartRefusal::NoAccount)
    ));
    assert!(matches!(
        refused(&|s| s.extra_usage_off_confirmed = false),
        Some(StartRefusal::ExtraUsageNotConfirmed)
    ));
    assert!(matches!(
        refused(&|s| s.window = Duration::ZERO),
        Some(StartRefusal::Window(_))
    ));
    assert!(matches!(
        refused(&|s| s.window = WINDOW + Duration::from_secs(1)),
        Some(StartRefusal::Window(_))
    ));
    // The sheet may not be inside the credential store.
    let store = rig.dir.path().to_path_buf();
    assert!(matches!(
        refused(&|s| s.store = store.clone()),
        Some(StartRefusal::Sheet(_))
    ));
    assert!(rig.start(false, false).arm(&[]).is_ok());
    // A second start into the same sheet is refused: a measurement is made once.
    assert!(matches!(
        rig.start(false, false).arm(&[]),
        Err(StartRefusal::Sheet(_))
    ));
}

// Given: a sheet that cannot be written (a full disk)
// Then: nothing is sent: a send that cannot be put on the sheet first is not made
#[tokio::test]
async fn a_sheet_that_cannot_be_written_means_no_send() {
    let rig = Rig::new();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let sheet = super::sheet::Sheet::over(full, "/dev/full".into());
    let armed = super::plan::Armed::over(rig.start(false, false), sheet);
    let sdk = Scripted::new(pair(5000, 600));
    let report = Harness::new(
        armed,
        &sdk,
        None,
        Pace {
            gap: Duration::ZERO,
        },
    )
    .run()
    .await;
    assert_eq!(sdk.arrivals(), 0);
    assert_eq!(report.ending, Ending::SheetFailed);
}

// Given: markers of the repeat
// Then: they are not in any input of the first pair
#[test]
fn the_repeat_markers_are_unused_by_the_first_pair() {
    for side in [fixture::Side::A, fixture::Side::B] {
        let first = fixture::first_input(side, PRIMARY);
        assert!(!first.contains(REPEAT.x) && !first.contains(REPEAT.y));
    }
}
