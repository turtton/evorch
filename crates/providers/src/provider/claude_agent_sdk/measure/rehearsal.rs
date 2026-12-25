//! The rehearsal of the harness against a scripted backend (P2-HARNESS): every stop rule is
//! injected one at a time and what is counted is what the backend received afterwards. Whatever
//! the harness decided, a call that was not made is a call the backend never saw.

use std::{
    collections::{HashMap, VecDeque},
    os::unix::fs::PermissionsExt,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;

use crate::{
    ChatRequest, ContentBlock, Message, ProviderError, Role,
    provider::claude_agent_sdk::{LaunchFailure, LaunchFailureNote, ModelUsageSeen, SdkSignal},
};

use super::{
    budget::WINDOW,
    driver::{CallOutput, Done, Driver},
    fixture::{self, PRIMARY, REPEAT},
    judge::LaterTurn,
    plan::{Ending, Harness, Pace, Parallel, Report, Start, StartRefusal, UpstreamOverlap},
    stop::{QuotaWarningPolicy, StopReason},
};

const MODEL: &str = "claude-sonnet-5-6";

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
    /// What the launch noted when it failed, for an error reply.
    launch: Option<LaunchFailureNote>,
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
        launch: None,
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
    /// How long a call takes (so that two calls can be in flight together).
    delay: Duration,
    /// Calls wait for each other: nothing is ever in flight with another call.
    serialize: bool,
    gate: tokio::sync::Mutex<()>,
    in_flight: AtomicU32,
    max_in_flight: AtomicU32,
    /// What reached the backend, in order: `send <run>` and `release <runs>`.
    events: Mutex<Vec<String>>,
    /// What `release` answers.
    release_confirms: AtomicBool,
    /// What `preflight` finds missing, if anything.
    preflight: Option<&'static str>,
}

impl Scripted {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            delay: Duration::from_millis(5),
            serialize: false,
            gate: tokio::sync::Mutex::new(()),
            in_flight: AtomicU32::new(0),
            max_in_flight: AtomicU32::new(0),
            events: Mutex::new(Vec::new()),
            release_confirms: AtomicBool::new(true),
            preflight: None,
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
            "model": MODEL, "max_tokens": fixture::MAX_OUTPUT_TOKENS, "messages": messages,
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

    async fn preflight(&self) -> Result<(), &'static str> {
        self.events.lock().unwrap().push("preflight".to_owned());
        self.preflight.map_or(Ok(()), Err)
    }

    async fn send(&self, request: &ChatRequest) -> CallOutput {
        let _gate = if self.serialize {
            Some(self.gate.lock().await)
        } else {
            None
        };
        let began = Instant::now();
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        let run = request.observation.as_ref().unwrap().run_id.clone();
        self.events.lock().unwrap().push(format!("send {run}"));
        tokio::time::sleep(self.delay).await;
        let mut output = self.answer(request);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        output.began = began;
        output.ended = Instant::now();
        output
    }

    async fn release(&self, runs: &[String]) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .push(format!("release {}", runs.join(",")));
        if self.release_confirms.load(Ordering::SeqCst) {
            Vec::new()
        } else {
            runs.to_vec()
        }
    }
}

impl Scripted {
    fn answer(&self, request: &ChatRequest) -> CallOutput {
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
                began: Instant::now(),
                ended: Instant::now(),
                cut: false,
                launch_failure: None,
            };
        };
        if let Some(error) = reply.error {
            return CallOutput {
                result: Err(error),
                signals: if self.signals {
                    reply.extra_signals
                } else {
                    Vec::new()
                },
                signals_lost: false,
                first_delta: None,
                total: Duration::from_millis(1),
                began: Instant::now(),
                ended: Instant::now(),
                cut: false,
                launch_failure: reply.launch,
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
                rate_limit_type: None,
                utilization: None,
                resets_at: None,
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
            began: Instant::now(),
            ended: Instant::now(),
            cut: false,
            launch_failure: None,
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
            began_at: SystemTime::now(),
            window: WINDOW,
            native,
            repeat,
            extra_usage_off_confirmed: true,
            quota_warning: QuotaWarningPolicy::Stop,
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
    let mut a = ok(total + 200, total + 100);
    a.answer = Some("lantern-cedar-4172".to_owned());
    let mut b = ok(total + 200, total + 100);
    b.answer = Some("harbor-quartz-9305".to_owned());
    vec![a, b]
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
    assert!(
        report
            .parallel
            .as_ref()
            .is_some_and(|p| p.completed && p.not_crossed)
    );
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

// The shared-prefix control cannot establish per-session reuse; only the two own-input reads can.
#[tokio::test]
async fn zero_b1_read_advances_to_a2_and_b2() {
    let rig = Rig::new();
    let mut replies = vec![ok(5000, 0), ok(5000, 0), ok(5100, 5000), ok(5100, 5000)];
    replies.extend(parallel(5000));
    let sdk = Scripted::new(replies);
    let report = rig.run(rig.start(false, false), &sdk, None).await;

    assert_eq!(report.ending, Ending::Completed);
    assert_eq!(report.cache_passed, Some(true));
    assert_eq!(sdk.arrivals(), 6);
    let runs: Vec<String> = sdk
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(run, _)| run.clone())
        .collect();
    assert_eq!(
        &runs[..4],
        ["stage2-1-A", "stage2-1-B", "stage2-1-A", "stage2-1-B"]
    );
}

// B2's common-prefix-only read stays below its own first-input threshold, even after A2 passes.
#[tokio::test]
async fn a_common_prefix_only_hit_does_not_pass_the_follow_up() {
    let replies = vec![ok(5000, 0), ok(5000, 600), ok(5100, 5000), ok(5100, 600)];
    let (report, arrivals, _) = arrivals_of(replies, true).await;

    assert_eq!(arrivals, 4, "the failed B2 prevents any later calls");
    assert_eq!(report.cache_passed, Some(false));
    assert_eq!(report.ending, Ending::Stopped(StopReason::CacheFailed));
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
    let mut replies = vec![ok(5000, 0), ok(5001, 600)];
    replies.extend(pair(5000, 600));
    let rig = Rig::new();
    let sdk = Scripted::new(replies);
    let report = rig.run(rig.start(true, false), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 6);
    assert_eq!(report.cache_passed, Some(true));
    assert!(report.unmeasured.contains(&"parallel"));
    assert_eq!(report.parallel, None);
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
    let replies = vec![ok(5000, 0), ok(5001, 600), ok(5000, 0), ok(5001, 600)];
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
            rate_limit_type: None,
            utilization: None,
            resets_at: None,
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
    long.output = fixture::MAX_OUTPUT_TOKENS + 1;
    let mut auxiliary = ok(5000, 0);
    auxiliary.extra_model_tokens = 700;
    let mut retry = ok(5000, 0);
    retry.extra_signals = vec![SdkSignal::ApiRetry {
        attempt: Some(1),
        max_retries: Some(2),
        error_status: Some(529),
    }];
    let mut quota_warning = ok(5000, 0);
    quota_warning.extra_signals = vec![SdkSignal::RateLimit {
        status: Some("allowed_warning".into()),
        rate_limit_type: None,
        utilization: None,
        resets_at: None,
        is_using_overage: None,
        overage_in_use: None,
        overage_enabled: None,
        overage_status: None,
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
        (
            "a quota warning alone",
            quota_warning,
            StopReason::QuotaWarning,
        ),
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

/// The reply of a call whose notice is about `window` (an extra notice after the default one).
fn notice(status: &str, window: &str, utilization: f64, overage_status: Option<&str>) -> SdkSignal {
    SdkSignal::RateLimit {
        status: Some(status.into()),
        rate_limit_type: Some(window.into()),
        utilization: Some(utilization),
        resets_at: Some(1_800_000_000.0),
        is_using_overage: None,
        overage_in_use: None,
        overage_enabled: Some(false),
        overage_status: overage_status.map(str::to_owned),
    }
}

/// A start that chose to record the ordinary window's warning.
fn recording(rig: &Rig) -> Start {
    Start {
        quota_warning: QuotaWarningPolicy::Record,
        ..rig.start(false, false)
    }
}

// Given: the same warning (the ordinary window is past a warning threshold) on every call, and
//        an overage that is `rejected` (not usable: the account's wanted state)
// When: the start did not choose to record it / when it did
// Then: without the choice the measurement ends at the first call; with it all six calls are made
//       and judged, the warning is kept in every call's record with the window, the fraction used
//       and the reset it came with, and the start record says the choice was made
#[tokio::test]
async fn a_warning_stops_by_default_and_is_only_recorded_when_the_person_chose_it() {
    let warned = |mut reply: Reply| {
        reply.extra_signals = vec![notice(
            "allowed_warning",
            "seven_day",
            0.14,
            Some("rejected"),
        )];
        reply
    };
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let replies = || replies.clone().into_iter().map(warned).collect::<Vec<_>>();

    let rig = Rig::new();
    let sdk = Scripted::new(replies());
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 1);
    assert_eq!(report.ending, Ending::Stopped(StopReason::QuotaWarning));
    assert_eq!(rig.sheet()[0]["quota_warning"], "stop");

    let rig = Rig::new();
    let sdk = Scripted::new(replies());
    let report = rig.run(recording(&rig), &sdk, None).await;
    assert_eq!(report.ending, Ending::Completed, "{report:?}");
    assert_eq!(sdk.arrivals(), 6);
    let sheet = rig.sheet();
    assert_eq!(sheet[0]["record"], "start");
    assert_eq!(sheet[0]["quota_warning"], "record");
    let results: Vec<_> = sheet.iter().filter(|r| r["record"] == "result").collect();
    assert_eq!(results.len(), 6);
    for result in results {
        assert_eq!(result["stop"], serde_json::Value::Null);
        let seen = &result["observed"];
        assert_eq!(seen["quota_status"], "allowed_warning");
        assert_eq!(seen["quota_window"], "seven_day");
        assert_eq!(seen["quota_utilization"], 0.14);
        assert_eq!(seen["quota_resets_at"], 1_800_000_000.0);
        assert_eq!(seen["overage_status"], "rejected");
    }
}

// Given: a start that chose to record warnings
// When: each other stop is injected on the first call, next to a warning where it can be
// Then: it ends there at once with one arrival: a rejected window, a 429, every overage sign, a
//       retry notice and a refused credential still stop
#[tokio::test]
async fn recording_a_warning_leaves_the_other_stops_in_place() {
    let with = |signal: SdkSignal| {
        let mut reply = ok(5000, 0);
        reply.extra_signals = vec![notice("allowed_warning", "five_hour", 0.14, None), signal];
        reply
    };
    let overage = |field: &str| SdkSignal::RateLimit {
        status: Some("allowed_warning".into()),
        rate_limit_type: Some("five_hour".into()),
        utilization: Some(0.14),
        resets_at: None,
        is_using_overage: (field == "using").then_some(true),
        overage_in_use: (field == "in_use").then_some(true),
        overage_enabled: (field == "enabled").then_some(true),
        overage_status: (field == "status").then(|| "allowed_warning".to_owned()),
    };
    let cases: Vec<(&str, Reply, StopReason)> = vec![
        (
            "a rejected window",
            with(notice("rejected", "five_hour", 1.0, None)),
            StopReason::RateLimited,
        ),
        (
            "a warning of the overage window",
            with(notice("allowed_warning", "overage", 0.14, None)),
            StopReason::QuotaWarning,
        ),
        (
            "a warning of the window that counts overflow",
            with(notice(
                "allowed_warning",
                "seven_day_overage_included",
                0.14,
                None,
            )),
            StopReason::QuotaWarning,
        ),
        (
            "a warning of a window nobody knows",
            with(notice("allowed_warning", "MARKER-window", 0.14, None)),
            StopReason::QuotaWarning,
        ),
        (
            "a warning that names no window",
            with({
                let mut unnamed = notice("allowed_warning", "five_hour", 0.14, None);
                if let SdkSignal::RateLimit {
                    rate_limit_type, ..
                } = &mut unnamed
                {
                    *rate_limit_type = None;
                }
                unnamed
            }),
            StopReason::QuotaWarning,
        ),
        (
            "a status that is not known",
            with(notice("something_new", "five_hour", 0.1, None)),
            StopReason::QuotaWarning,
        ),
        (
            "is_using_overage",
            with(overage("using")),
            StopReason::Overage("is_using_overage"),
        ),
        (
            "overage_in_use",
            with(overage("in_use")),
            StopReason::Overage("overage_in_use"),
        ),
        (
            "overage_enabled",
            with(overage("enabled")),
            StopReason::Overage("overage_enabled"),
        ),
        (
            "overage_status",
            with(overage("status")),
            StopReason::Overage("overage_status"),
        ),
        (
            "a retry notice",
            with(SdkSignal::ApiRetry {
                attempt: Some(1),
                max_retries: Some(2),
                error_status: Some(529),
            }),
            StopReason::RetryAnnounced,
        ),
        (
            "a retried 401",
            with(SdkSignal::ApiRetry {
                attempt: Some(1),
                max_retries: Some(2),
                error_status: Some(401),
            }),
            StopReason::RefusedAndResent,
        ),
        (
            "an HTTP 429",
            fails(ProviderError::RateLimited { retry_after: None }),
            StopReason::RateLimited,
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
        let rig = Rig::new();
        let sdk = Scripted::new(vec![reply, ok(5000, 600)]);
        let report = rig.run(recording(&rig), &sdk, None).await;
        assert_eq!(sdk.arrivals(), 1, "{case}");
        assert_eq!(report.ending, Ending::Stopped(reason), "{case}");
    }
}

// Given: a start that chose to record warnings, and a notice that names a window nobody knows (a
//        marker made up for the test), once with a warning and once plain, and the overage
//        window's plain `rejected` overage alone
// Then: the unknown window's warning stops at its call (one arrival) and neither the marker nor
//       any other free text is on the sheet, which holds `other` for the window; the plain
//       notice and the overage `rejected` alone do not stop
#[tokio::test]
async fn an_unknown_window_name_never_reaches_the_sheet_and_overage_rejected_alone_goes_on() {
    let marker = "MARKER-0f3a9c";
    let rig = Rig::new();
    let mut reply = ok(5000, 0);
    reply.extra_signals = vec![notice("allowed_warning", marker, 0.14, Some("rejected"))];
    let sdk = Scripted::new(vec![reply, ok(5000, 600)]);
    let report = rig.run(recording(&rig), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 1);
    assert_eq!(report.ending, Ending::Stopped(StopReason::QuotaWarning));
    let text =
        std::fs::read_to_string(rig.dir.path().join("question-0123456789abcdef.jsonl")).unwrap();
    assert!(!text.contains("MARKER"), "{text}");
    assert!(text.contains(r#""quota_window":"other""#), "{text}");

    let rig = Rig::new();
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let replies: Vec<Reply> = replies
        .into_iter()
        .map(|mut reply| {
            reply.extra_signals = vec![notice("allowed", marker, 0.14, Some("rejected"))];
            reply
        })
        .collect();
    let sdk = Scripted::new(replies);
    let report = rig.run(recording(&rig), &sdk, None).await;
    assert_eq!(report.ending, Ending::Completed, "{report:?}");
    let text =
        std::fs::read_to_string(rig.dir.path().join("question-0123456789abcdef.jsonl")).unwrap();
    assert!(!text.contains("MARKER"), "{text}");
}

// Given: a start that chose to record warnings, and a window that is rejected on a later call
// Then: the earlier warnings did not stop it, and the rejection ends it at that call
#[tokio::test]
async fn a_warning_that_became_a_rejection_stops_at_the_call_that_showed_it() {
    let mut first = ok(5000, 0);
    first.extra_signals = vec![notice(
        "allowed_warning",
        "seven_day",
        0.14,
        Some("rejected"),
    )];
    let mut second = ok(5000, 600);
    second.extra_signals = vec![notice("rejected", "seven_day", 1.0, Some("rejected"))];
    let rig = Rig::new();
    let sdk = Scripted::new(vec![first, second, ok(5100, 5000)]);
    let report = rig.run(recording(&rig), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 2);
    assert_eq!(report.ending, Ending::Stopped(StopReason::RateLimited));
}

// Given: a refused credential at each place of the measurement
// Then: the measurement ends there and nothing arrives after it. What is recorded is what the
//       host confirmed (the refusals) and, apart, the most resends the pinned CLI can have made
//       for them (a maximum, never a count of arrivals); the resends are no attempt: the
//       attempts left are the six minus the sends that were reserved
#[tokio::test]
async fn a_refused_credential_ends_everything_and_its_resends_are_no_attempts() {
    let refused = || {
        fails(ProviderError::Http {
            status: 401,
            body: String::new(),
        })
    };
    // The first send.
    let (report, arrivals, rig) = arrivals_of(vec![refused(), ok(5000, 600)], true).await;
    assert_eq!(arrivals, 1);
    assert_eq!(report.ending, Ending::Stopped(StopReason::Unauthorized));
    assert_eq!(report.refusals_confirmed, 1);
    assert_eq!(report.resends_max_expected, 2);
    assert_eq!(report.sdk_left, 5, "the resends took no attempt");
    let sheet = rig.sheet();
    let result = sheet.iter().find(|r| r["record"] == "result").unwrap();
    assert_eq!(result["refusal"], "final_401");
    assert_eq!(result["resends_max_expected"], 2);
    assert!(
        result["arrivals_observed"].is_null(),
        "the host cannot see what arrived"
    );
    // A follow-up, after two sends that were processed.
    let mut replies = vec![ok(5000, 0), ok(5000, 600), refused()];
    replies.push(ok(5100, 5000));
    let (report, arrivals, rig) = arrivals_of(replies, true).await;
    assert_eq!(arrivals, 3, "nothing arrives after the refusal");
    assert_eq!(report.refusals_confirmed, 1);
    assert_eq!(report.sdk_left, 3);
    let results: Vec<_> = rig
        .sheet()
        .into_iter()
        .filter(|r| r["record"] == "result")
        .collect();
    assert_eq!(results[2]["refusal"], "final_401");
    assert!(results[0]["refusal"].is_null());
    assert_eq!(results[0]["resends_max_expected"], 0);
    // Both sides of the parallel pair refused: two refusals confirmed, at most four resends
    // (a maximum), and six sends at most.
    let mut replies = pair(5000, 600);
    replies.extend([refused(), refused()]);
    let (report, arrivals, _) = arrivals_of(replies, true).await;
    assert_eq!(arrivals, 6);
    assert_eq!(report.refusals_confirmed, 2);
    assert_eq!(
        report.resends_max_expected,
        2 * super::budget::REFUSED_CREDENTIAL_RESENDS
    );
    assert_eq!(report.sdk_left, 0);
    assert_eq!(report.ending, Ending::Stopped(StopReason::Unauthorized));
    // One side refused, the other processed: nothing is inferred of the other side, and the
    // processed one stays in the denominator.
    let mut replies = pair(5000, 600);
    replies.extend([ok(5200, 5100), refused()]);
    let (report, arrivals, _) = arrivals_of(replies, true).await;
    assert_eq!(arrivals, 6);
    assert_eq!(report.refusals_confirmed, 1);
    assert_eq!(report.resends_max_expected, 2);
    assert_eq!(report.calls.len(), 6);
}

// Given: a credential refused once and then accepted (the CLI refreshed and sent again), at the
//        first call and at a follow-up, with the call ending as a success
// Then: the host observes the refusal from the CLI's own typed notice (nothing of the service's
//       side is told to the harness), the whole measurement ends at that call whatever its
//       outcome, nothing is sent after it, and the later success does not undo it
#[tokio::test]
async fn a_refusal_the_cli_recovered_from_still_ends_everything() {
    let recovered = |mut reply: Reply| {
        reply.extra_signals = vec![SdkSignal::ApiRetry {
            attempt: Some(0),
            max_retries: Some(0),
            error_status: Some(401),
        }];
        reply
    };
    for (case, replies, arrivals_expected, left) in [
        (
            "the first call",
            vec![recovered(ok(5000, 0)), ok(5000, 600)],
            1,
            5,
        ),
        (
            "a follow-up",
            vec![
                ok(5000, 0),
                ok(5000, 600),
                recovered(ok(5100, 5000)),
                ok(5100, 5000),
            ],
            3,
            3,
        ),
    ] {
        let (report, arrivals, rig) = arrivals_of(replies, true).await;
        assert_eq!(arrivals, arrivals_expected, "{case}");
        assert_eq!(
            report.ending,
            Ending::Stopped(StopReason::RefusedAndResent),
            "{case}"
        );
        assert_eq!(report.refusals_confirmed, 1, "{case}");
        assert_eq!(
            report.sdk_left, left,
            "{case}: the call that went through is reserved"
        );
        let last = rig
            .sheet()
            .into_iter()
            .rfind(|r| r["record"] == "result")
            .unwrap();
        assert_eq!(last["outcome"], "completed", "{case}: it did succeed");
        assert_eq!(last["refusal"], "retried_401", "{case}");
        assert_eq!(
            last["observed"]["retry_notice"]["error_status"], 401,
            "{case}"
        );
    }
}

// Given: a measurement whose window began before the allowance was armed (the login that was
//        made for it took the time)
// Then: what is left is what the sheet says and what the budget works with; a window that is
//       used up (or has less than one call's time left) refuses to start, and nothing is made
#[tokio::test]
async fn the_window_began_with_the_first_connection_and_the_time_is_not_given_back() {
    let rig = Rig::new();
    let mut start = rig.start(false, false);
    start.began_at = SystemTime::now() - Duration::from_secs(5 * 60);
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let sdk = Scripted::new(replies);
    let report = rig.run(start, &sdk, None).await;
    assert_eq!(report.ending, Ending::Completed);
    let sheet = rig.sheet();
    let remaining = sheet[0]["remaining_secs"].as_u64().unwrap();
    assert!(
        (14 * 60 + 50..=15 * 60).contains(&remaining),
        "{remaining} s left of 20 minutes after 5 minutes of login"
    );
    // Used up, or too little left for a call, or begun in the future.
    for (case, began_at) in [
        (
            "used up",
            SystemTime::now() - WINDOW - Duration::from_secs(1),
        ),
        (
            "less than a call is left",
            SystemTime::now() - WINDOW + Duration::from_secs(30),
        ),
    ] {
        let rig = Rig::new();
        let mut start = rig.start(false, false);
        start.began_at = began_at;
        assert!(
            matches!(start.arm(&[]), Err(StartRefusal::Expired(_))),
            "{case}"
        );
    }
    let rig = Rig::new();
    let mut start = rig.start(false, false);
    start.began_at = SystemTime::now() + Duration::from_secs(600);
    assert!(matches!(start.arm(&[]), Err(StartRefusal::Window(_))));
}

// Given: a call that is still out when the agreed end comes
// Then: it is cut, its outcome is unknown and stays in the sheet and the denominator, nothing is
//       sent after it, and the sessions are ended
#[tokio::test(start_paused = true)]
async fn a_call_is_cut_by_the_agreed_end_and_stays_unknown() {
    let rig = Rig::new();
    let mut start = rig.start(false, false);
    // 100 seconds left: a call may start (90 s needed), and the Scripted call takes longer.
    start.began_at = SystemTime::now() - WINDOW + Duration::from_secs(100);
    let mut sdk = Scripted::new(pair(5000, 600));
    sdk.delay = Duration::from_secs(1000);
    let report = rig.run(start, &sdk, None).await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::Deadline));
    assert_eq!(
        sdk.arrivals(),
        0,
        "the call was cut before the backend answered"
    );
    assert_eq!(report.calls.len(), 1);
    assert_eq!(report.sdk_left, 5, "the cut call stays reserved");
    let results: Vec<_> = rig
        .sheet()
        .into_iter()
        .filter(|r| r["record"] == "result")
        .collect();
    assert_eq!(results[0]["outcome"], "unknown");
    assert_eq!(results[0]["stop"], "Deadline");
    let events = sdk.events.lock().unwrap().clone();
    assert_eq!(events.last().unwrap(), "release stage2-1-A", "{events:?}");
    assert!(report.reclaimed);
}

// Given: a first pair that cannot be judged and a repeat that is allowed
// Then: the first pair's sessions are ended and confirmed gone before the first send of the
//       second pair; at the end of the measurement the rest are ended; an end that cannot be
//       confirmed stops the repeat and is reported
#[tokio::test]
async fn the_first_pair_is_ended_before_the_repeat_and_everything_at_the_end() {
    let mut replies = vec![ok(5000, 0), ok(5001, 600)];
    replies.extend(pair(5000, 600));
    let rig = Rig::new();
    let sdk = Scripted::new(replies);
    let report = rig.run(rig.start(true, false), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 6);
    let events = sdk.events.lock().unwrap().clone();
    let at = |what: &str| events.iter().position(|e| e == what).unwrap();
    assert_eq!(
        events.iter().filter(|e| e.starts_with("release")).count(),
        2,
        "{events:?}"
    );
    assert!(
        at("release stage2-1-A,stage2-1-B") < at("send stage2-2-A"),
        "{events:?}"
    );
    assert!(at("send stage2-2-B") < at("release stage2-2-A,stage2-2-B"));
    assert!(report.reclaimed);
    assert!(rig.sheet().iter().any(|r| r["record"] == "reclaimed"
        && r["when"] == "before_repeat"
        && r["confirmed"] == true));
    // The end of the first pair cannot be confirmed.
    let rig = Rig::new();
    let sdk = Scripted::new(vec![ok(5000, 0), ok(5001, 600)]);
    sdk.release_confirms.store(false, Ordering::SeqCst);
    let report = rig.run(rig.start(true, false), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 2, "the second pair was not started");
    assert_eq!(report.ending, Ending::Stopped(StopReason::NotReclaimed));
    assert!(!report.reclaimed);
}

// Given: a pair that passes the second turns, and a parallel pair whose third turns read only the
//        first request's input (the second turns' line, T1 - 32, is reached by that alone) or
//        the whole second request's input but nothing of one side
// Then: the numbers of each third turn are computed and written, and the measurement ends as a
//       cache failure after both were sent, exactly when a third turn misses either criterion
#[tokio::test]
async fn a_third_turn_that_reads_only_the_first_entry_ends_the_measurement_as_a_cache_failure() {
    let third = |a_read, b_read| {
        let mut replies = pair(5000, 600);
        let mut sides = parallel(5000);
        sides[0].read = a_read;
        sides[1].read = b_read;
        replies.extend(sides);
        replies
    };
    // Both read the first request's input alone: short of the second request's line by 68.
    let rig = Rig::new();
    let sdk = Scripted::new(third(5000, 5000));
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(sdk.arrivals(), 6, "both third turns were sent");
    assert_eq!(report.ending, Ending::Stopped(StopReason::CacheFailed));
    let parallel = report.parallel.expect("the pair was sent");
    assert!(parallel.completed && parallel.not_crossed);
    let missed = LaterTurn {
        reaches_previous_line: false,
        reads_past_first_entry: false,
        short_by_previous: 68,
    };
    assert_eq!(parallel.a_third_turn, Some(missed));
    assert_eq!(parallel.b_third_turn, Some(missed));
    assert!(!parallel.third_turns_hold());
    let sheet = rig.sheet();
    let record = sheet.iter().find(|r| r["record"] == "parallel").unwrap();
    assert_eq!(record["a_third_short_by_previous"], 68);
    assert_eq!(record["b_third_reads_past_first_entry"], false);
    // One side short by one token fails the measurement; both on the line hold.
    for (a_read, b_read, holds) in [(5068, 5068, true), (5068, 5067, false), (5067, 5100, false)] {
        let rig = Rig::new();
        let sdk = Scripted::new(third(a_read, b_read));
        let report = rig.run(rig.start(false, false), &sdk, None).await;
        let parallel = report.parallel.expect("the pair was sent");
        assert_eq!(parallel.third_turns_hold(), holds, "{a_read} {b_read}");
        assert_eq!(
            report.ending == Ending::Completed,
            holds,
            "{a_read} {b_read}: {:?}",
            report.ending
        );
    }
}

// Given: a parallel pair that was sent, with the sends running together on the host and, in
//        another run, one after the other
// Then: the report never says the service processed them together: both completed with their
//       own answers, and the upstream overlap is unconfirmed either way; the sheet's times are
//       named as the host's and decide nothing
#[tokio::test]
async fn a_parallel_pair_is_completed_and_not_crossed_but_never_confirmed_upstream() {
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let rig = Rig::new();
    let sdk = Scripted::new(replies.clone());
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(
        report.parallel,
        Some(Parallel {
            completed: true,
            not_crossed: true,
            upstream_overlap: UpstreamOverlap::Unconfirmed,
            // A3 and B3 read the whole of the second request's input.
            a_third_turn: Some(LaterTurn {
                reaches_previous_line: true,
                reads_past_first_entry: true,
                short_by_previous: 0,
            }),
            b_third_turn: Some(LaterTurn {
                reaches_previous_line: true,
                reads_past_first_entry: true,
                short_by_previous: 0,
            }),
        })
    );
    assert!(report.unmeasured.contains(&"parallel_upstream_overlap"));
    assert_eq!(sdk.max_in_flight.load(Ordering::SeqCst), 2);
    let sheet = rig.sheet();
    let record = sheet.iter().find(|r| r["record"] == "parallel").unwrap();
    assert_eq!(record["upstream_overlap"], "unconfirmed");
    for side in ["a", "b"] {
        assert_eq!(record[format!("{side}_third_reaches_previous_line")], true);
        assert_eq!(record[format!("{side}_third_reads_past_first_entry")], true);
        assert_eq!(record[format!("{side}_third_short_by_previous")], 0);
    }
    assert!(record["host_overlap_ms"].as_u64().unwrap() > 0);
    assert!(
        record.get("overlap_ms").is_none(),
        "no unqualified overlap field"
    );

    // The same pair when the host's sends cannot have overlapped: the verdict is the same
    // (nothing the host sees tells the two apart upstream), and the host times say so.
    let rig = Rig::new();
    let mut sdk = Scripted::new(replies);
    sdk.serialize = true;
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(sdk.max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(
        report.parallel.as_ref().map(|p| p.upstream_overlap),
        Some(UpstreamOverlap::Unconfirmed)
    );
    let sheet = rig.sheet();
    let record = sheet.iter().find(|r| r["record"] == "parallel").unwrap();
    assert_eq!(record["host_overlap_ms"], 0);
}

// Given: a measurement that ends before the parallel pair is sent
// Then: nothing is said of the pair at all
#[tokio::test]
async fn a_pair_that_was_not_sent_is_not_measured() {
    let (report, _, _) = arrivals_of(vec![ok(5000, 0), ok(5001, 600)], false).await;
    assert_eq!(report.parallel, None);
}

// Given: a call with no overage item and a failed call that carried one
// Then: what did not arrive is listed in both, an observed item is not, and the CLI's default
//       `false` is no observation
#[tokio::test]
async fn the_sheet_lists_what_did_not_arrive_for_finished_and_failed_calls() {
    let rig = Rig::new();
    let mut failing = fails(ProviderError::Http {
        status: 500,
        body: String::new(),
    });
    failing.extra_signals = vec![SdkSignal::RateLimit {
        status: Some("allowed".into()),
        rate_limit_type: None,
        utilization: None,
        resets_at: None,
        is_using_overage: Some(false),
        overage_in_use: Some(false),
        overage_enabled: None,
        overage_status: None,
    }];
    let sdk = Scripted::new(vec![ok(5000, 0), failing]);
    rig.run(rig.start(false, false), &sdk, None).await;
    let results: Vec<_> = rig
        .sheet()
        .into_iter()
        .filter(|r| r["record"] == "result")
        .collect();
    let listed = |r: &serde_json::Value| -> Vec<String> {
        r["not_observed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let first = listed(&results[0]);
    assert!(!first.contains(&"rate_limit_window".to_owned()));
    for item in [
        "is_using_overage",
        "overage_in_use",
        "overage_enabled",
        "overage_status",
        "retry_notice",
    ] {
        assert!(first.contains(&item.to_owned()), "{item}: {first:?}");
    }
    let failed = listed(&results[1]);
    assert!(!failed.contains(&"overage_in_use".to_owned()), "{failed:?}");
    assert!(failed.contains(&"overage_enabled".to_owned()), "{failed:?}");
    assert!(
        failed.contains(&"is_using_overage".to_owned()),
        "{failed:?}"
    );
}

// Given: a failed call that carried a quota warning and an explicit `false`, and a finished call
//        that carried neither
// Then: the sheet, read back, holds the values as they arrived (an explicit false is a value, a
//       CLI default `false` of the overage use is not one, a field that did not arrive is null),
//       for the failed call as for the finished one, beside the failure's own reason
#[tokio::test]
async fn the_sheet_read_back_holds_the_observed_values_of_every_call() {
    let rig = Rig::new();
    let mut failing = fails(ProviderError::Http {
        status: 500,
        body: String::new(),
    });
    failing.extra_signals = vec![SdkSignal::RateLimit {
        status: Some("allowed_warning".into()),
        rate_limit_type: None,
        utilization: None,
        resets_at: None,
        is_using_overage: Some(false),
        overage_in_use: Some(false),
        overage_enabled: None,
        overage_status: Some("rejected".into()),
    }];
    let sdk = Scripted::new(vec![ok(5000, 0), failing]);
    rig.run(rig.start(false, false), &sdk, None).await;
    let results: Vec<_> = rig
        .sheet()
        .into_iter()
        .filter(|r| r["record"] == "result")
        .collect();
    let finished = &results[0]["observed"];
    assert_eq!(finished["quota_status"], "allowed");
    assert!(
        finished["is_using_overage"].is_null(),
        "a CLI default false is no value"
    );
    assert!(finished["overage_in_use"].is_null(), "it did not arrive");
    assert_eq!(finished["models"][0]["input_tokens"], 5000);
    let failed = &results[1];
    assert_eq!(failed["stop"], "Failed(Some(500))");
    assert_eq!(failed["outcome"], "failed");
    assert_eq!(failed["observed"]["quota_status"], "allowed_warning");
    assert_eq!(
        failed["observed"]["overage_in_use"], false,
        "an explicit false is a value"
    );
    assert_eq!(failed["observed"]["overage_status"], "rejected");
    assert!(failed["observed"]["overage_enabled"].is_null());
    assert!(failed["observed"]["is_using_overage"].is_null());
}

// Given: the native comparison permitted with a native backend that has replies, and each way
//        the measurement ends before it (no repeat for an unjudgeable pair, a second unjudgeable
//        pair, a failed follow-up, a stop)
// Then: no call reached the native backend, and the SDK side got only what led up to the end
#[tokio::test]
async fn no_end_before_the_native_comparison_reaches_the_native_backend() {
    let cases: Vec<(&str, Vec<Reply>, bool, u32)> = vec![
        (
            "no repeat allowed",
            vec![ok(5000, 0), ok(5001, 600)],
            false,
            2,
        ),
        (
            "the repeat is unjudgeable too",
            vec![ok(5000, 0), ok(5001, 600), ok(5000, 0), ok(5001, 600)],
            true,
            4,
        ),
        (
            "a follow-up that falls short",
            vec![ok(5000, 0), ok(5000, 600), ok(5100, 10)],
            true,
            3,
        ),
        (
            "a quota rejection",
            vec![fails(ProviderError::RateLimited { retry_after: None })],
            true,
            1,
        ),
    ];
    for (case, replies, repeat, sdk_arrivals) in cases {
        let rig = Rig::new();
        let sdk = Scripted::new(replies);
        let mut native = Scripted::new(vec![
            ok(3000, 0),
            ok(3100, 3000),
            ok(3000, 0),
            ok(3100, 3000),
        ]);
        native.signals = false;
        let report = rig.run(rig.start(repeat, true), &sdk, Some(&native)).await;
        assert_eq!(native.arrivals(), 0, "{case}");
        assert_eq!(sdk.arrivals(), sdk_arrivals, "{case}");
        assert!(matches!(report.ending, Ending::Stopped(_)), "{case}");
    }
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
    assert_eq!(
        report
            .parallel
            .as_ref()
            .map(|p| (p.completed, p.not_crossed)),
        Some((false, false))
    );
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
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the Claude Agent SDK provider runs on Linux only"
)]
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

fn launch_refused(failure: LaunchFailure, spawn_attempted: bool) -> Reply {
    Reply {
        launch: Some(LaunchFailureNote {
            failure,
            spawn_attempted,
        }),
        ..fails(ProviderError::Request(
            "Claude Agent SDK backend: a text that names the profile SYNTHETIC-MARKER-7f3a".into(),
        ))
    }
}

// Given: a first call whose launch failed before any process of it existed
// Then: the sheet says `failed_not_sent` with the kind of the failure as closed words, the
//       attempt stays reserved, nothing else is sent, and no text of the error is in the sheet
#[tokio::test]
async fn a_launch_that_failed_before_any_process_is_failed_not_sent() {
    let rig = Rig::new();
    let sdk = Scripted::new(vec![launch_refused(LaunchFailure::Spawn, false)]);
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::NotSent));
    assert_eq!(sdk.arrivals(), 1);
    assert_eq!(report.sdk_left, 5, "the reservation is not given back");
    let sheet = rig.sheet();
    let result = sheet.iter().find(|r| r["record"] == "result").unwrap();
    assert_eq!(result["outcome"], "failed_not_sent");
    assert_eq!(result["stop"], "NotSent");
    assert_eq!(result["failure_class"], "request");
    assert_eq!(result["launch_failure"], "spawn");
    let raw =
        std::fs::read_to_string(rig.dir.path().join("question-0123456789abcdef.jsonl")).unwrap();
    assert!(
        !raw.contains("SYNTHETIC-MARKER"),
        "no text of an error in the sheet"
    );
}

// Given: a launch that failed after its spawn was tried, whether the child was refused later (the
//        credential check) or the spawn itself returned an error (which does not prove that no
//        process exists: the exec can be confirmed and the monitoring of the child fail)
// Then: it is not "not sent": the outcome stays unknown, with the kind of the failure
#[tokio::test]
async fn a_launch_whose_spawn_was_tried_is_never_called_not_sent() {
    for (failure, word) in [
        (LaunchFailure::CredentialCheck, "credential_check"),
        (LaunchFailure::Spawn, "spawn"),
    ] {
        let rig = Rig::new();
        let sdk = Scripted::new(vec![launch_refused(failure, true)]);
        let report = rig.run(rig.start(false, false), &sdk, None).await;
        assert_eq!(report.ending, Ending::Stopped(StopReason::Failed(None)));
        let sheet = rig.sheet();
        let result = sheet.iter().find(|r| r["record"] == "result").unwrap();
        assert_eq!(result["outcome"], "unknown", "{word}");
        assert_eq!(result["failure_class"], "request");
        assert_eq!(result["launch_failure"], word);
    }
}

// Given: a failed call that is no launch failure
// Then: it has a class and no launch kind, and is never "not sent"
#[tokio::test]
async fn a_failure_outside_the_launch_has_a_class_and_is_not_not_sent() {
    let rig = Rig::new();
    let sdk = Scripted::new(vec![fails(ProviderError::Transport {
        message: "SYNTHETIC-MARKER-1c2d".into(),
    })]);
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::Failed(None)));
    let sheet = rig.sheet();
    let result = sheet.iter().find(|r| r["record"] == "result").unwrap();
    assert_eq!(result["outcome"], "unknown");
    assert_eq!(result["failure_class"], "transport");
    assert!(result["launch_failure"].is_null());
}

// Given: a host whose local check finds something missing
// Then: nothing is reserved or sent, the sheet says what is missing as a closed word, and the
//       attempts are all left
#[tokio::test]
async fn a_failed_local_check_ends_the_measurement_before_any_reservation() {
    let rig = Rig::new();
    let mut sdk = Scripted::new(pair(5000, 600));
    sdk.preflight = Some("relay_socket");
    let report = rig.run(rig.start(false, false), &sdk, None).await;
    assert_eq!(
        report.ending,
        Ending::Stopped(StopReason::LocalCheck("relay_socket"))
    );
    assert_eq!(sdk.arrivals(), 0, "nothing was sent");
    assert_eq!(report.sdk_left, 6, "nothing was reserved");
    assert!(report.calls.is_empty());
    let kinds: Vec<String> = rig
        .sheet()
        .iter()
        .map(|r| r["record"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds, ["start", "preflight", "end"]);
    let preflight = &rig.sheet()[1];
    assert_eq!(preflight["passed"], false);
    assert_eq!(preflight["problem"], "relay_socket");
}

// Given: a local check that passes
// Then: it is written to the sheet before the first reservation
#[tokio::test]
async fn a_passing_local_check_is_written_before_the_first_reservation() {
    let rig = Rig::new();
    let mut replies = pair(5000, 600);
    replies.extend(parallel(5000));
    let sdk = Scripted::new(replies);
    rig.run(rig.start(false, false), &sdk, None).await;
    let sheet = rig.sheet();
    let kinds: Vec<&str> = sheet
        .iter()
        .map(|r| r["record"].as_str().unwrap())
        .collect();
    assert_eq!(kinds[..3], ["start", "preflight", "reserved"]);
    assert_eq!(sheet[1]["passed"], true);
    assert!(sheet[1]["problem"].is_null());
    assert_eq!(sdk.events.lock().unwrap().first().unwrap(), "preflight");
}

// Given: the native comparison permitted and a native backend whose host side is not ready
// Then: the SDK side is not sent to either, and nothing is reserved
#[tokio::test]
async fn a_native_backend_that_is_not_ready_stops_before_the_sdk_side_sends() {
    let rig = Rig::new();
    let sdk = Scripted::new(pair(5000, 600));
    let mut native = Scripted::new(Vec::new());
    native.preflight = Some("bundle");
    let report = rig.run(rig.start(false, true), &sdk, Some(&native)).await;
    assert_eq!(
        report.ending,
        Ending::Stopped(StopReason::LocalCheck("bundle"))
    );
    assert_eq!(sdk.arrivals(), 0);
    assert_eq!(native.arrivals(), 0);
}
