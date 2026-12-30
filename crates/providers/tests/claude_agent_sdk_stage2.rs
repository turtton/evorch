//! Stage 2 preparation (ADR 0048): the product client of the SDK backend in its live
//! configuration against a synthetic dedicated profile and a loopback stand-in of the official
//! hosts. Non-ignored cache-gate tests; like the SDK E2E they need the pinned bundle
//! (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail, never skip, without it.
//!
//! What they establish is what the measurement relies on and cannot observe live: how many
//! requests reach the service for one host permission, whatever the service answers.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "claude_agent_sdk_bridge/diag.rs"]
mod diag;
#[path = "claude_agent_sdk_bridge/live_rig.rs"]
mod live_rig;
#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;
#[path = "claude_agent_sdk_bridge/tree.rs"]
#[allow(dead_code)]
mod tree;

use live_rig::LiveRig;
use mock::{Logged, MessagesFailure};
use providers::{
    ContentBlock, Role,
    provider::claude_agent_sdk::{
        SdkSignal, measure::fixture::MAX_OUTPUT_TOKENS, subscribe_signals,
    },
};

fn first_turn(text: &str) -> Vec<providers::Message> {
    vec![LiveRig::text(Role::User, text)]
}

/// How many requests arrived at the service for one permitted send that it answered with
/// `failure`, after waiting long enough for any send the CLI makes on its own.
async fn arrivals_after(failure: MessagesFailure) -> (LiveRig, usize, bool) {
    let rig = LiveRig::new().await;
    rig.mock.fail_messages(failure);
    let outcome = rig.send("run-fail", &first_turn("hello there")).await;
    rig.settle().await;
    let arrived = rig.mock.requests().len();
    (rig, arrived, outcome.is_err())
}

/// The requests the darwin CLI of the pin may make at the start of a CLI process, before its
/// first turn, and the linux CLI never does under the same bridge environment
/// (`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` is set for both): the organisation's policy limits
/// and settings, on the API host. Whether it makes them depends on the host (seen on one Mac and in
/// one CI suite, not in another). A macOS CLI difference recorded in ADR 0053 D3.
const OPTIONAL_START_PATHS: [&str; 2] = [
    "/api/claude_code/policy_limits",
    "/api/claude_code/settings",
];
const API_HOST: &str = "api.anthropic.com";

fn is(entry: &Logged, method: &str, path: &str) -> bool {
    entry.host == API_HOST && entry.method == method && entry.path == path
}

fn is_optional_start_request(entry: &Logged) -> bool {
    OPTIONAL_START_PATHS
        .iter()
        .any(|path| is(entry, "GET", path))
}

/// One place of an expected request sequence: a request exactly as given, or the known place
/// where a CLI process's optional start requests may come (each at most once, in either order,
/// or not at all).
enum Step {
    Request(Logged),
    OptionalStart,
}

/// Whether `log`, in arrival order, is exactly `expected`. Optional start requests are accepted
/// only at an [`Step::OptionalStart`] place and only where `allow` (macOS); anywhere else, twice at
/// one place, or on Linux, they are unexpected requests.
fn matches_sequence(log: &[Logged], expected: &[Step], allow: bool) -> Result<(), String> {
    let mut at = 0;
    for step in expected {
        match step {
            Step::Request(want) => {
                if log.get(at) != Some(want) {
                    return Err(format!("request {at} is not {want:?}: {log:?}"));
                }
                at += 1;
            }
            Step::OptionalStart => {
                let mut taken: Vec<&str> = Vec::new();
                while let Some(entry) = log.get(at)
                    && allow
                    && is_optional_start_request(entry)
                    && !taken.contains(&entry.path.as_str())
                {
                    taken.push(&entry.path);
                    at += 1;
                }
            }
        }
    }
    if at == log.len() {
        Ok(())
    } else {
        Err(format!("request {at} was not expected: {log:?}"))
    }
}

/// Asserts that what reached a rig's service is exactly `expected`, as this platform allows.
fn assert_sequence(rig: &LiveRig, expected: &[Step]) {
    matches_sequence(&rig.mock.request_log(), expected, cfg!(target_os = "macos"))
        .unwrap_or_else(|why| panic!("{why}"));
}

fn logged(host: &str, method: &str, path: &str) -> Logged {
    Logged {
        host: host.into(),
        method: method.into(),
        path: path.into(),
    }
}

fn profile_lookup() -> Logged {
    logged(API_HOST, "GET", "/api/oauth/profile")
}

fn messages() -> Logged {
    logged(API_HOST, "POST", "/v1/messages")
}

fn token_refresh() -> Logged {
    logged("platform.claude.com", "POST", "/v1/oauth/token")
}

fn settings() -> Logged {
    logged(API_HOST, "GET", "/api/claude_code/settings")
}

fn policy_limits() -> Logged {
    logged(API_HOST, "GET", "/api/claude_code/policy_limits")
}

/// One start on a valid credential, then its one permitted send.
fn one_send() -> Vec<Step> {
    vec![
        Step::Request(profile_lookup()),
        Step::OptionalStart,
        Step::Request(messages()),
    ]
}

/// One start on a valid credential, then two turns.
fn two_turns_fresh() -> Vec<Step> {
    vec![
        Step::Request(profile_lookup()),
        Step::OptionalStart,
        Step::Request(messages()),
        Step::Request(messages()),
    ]
}

/// A start on an expired credential: the refresh, the first CLI's lookup and its lookup again,
/// that CLI's start requests; then the one restart, its lookup and start requests, and two turns.
fn two_turns_expired() -> Vec<Step> {
    vec![
        Step::Request(token_refresh()),
        Step::Request(profile_lookup()),
        Step::Request(profile_lookup()),
        Step::OptionalStart,
        Step::Request(profile_lookup()),
        Step::OptionalStart,
        Step::Request(messages()),
        Step::Request(messages()),
    ]
}

macro_rules! one_arrival {
    ($name:ident, $failure:expr) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            let (rig, arrived, failed) = arrivals_after($failure).await;
            assert!(failed, "the failure reaches the host as a failure");
            assert_eq!(
                arrived, 1,
                "one host permission is one upstream attempt: no internal resend"
            );
            assert_sequence(&rig, &one_send());
        }
    };
}

// Given: the service answers the one permitted send with each failure it can
// When: the host waits for any send the CLI makes by itself
// Then: exactly one request arrived, the failure is the host's to see, and nothing else was
//       asked of the service (no retry, no fallback to another request)
one_arrival!(
    a_429_is_not_sent_again,
    MessagesFailure::Status(
        429,
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#.into()
    )
);
one_arrival!(
    a_500_is_not_sent_again,
    MessagesFailure::Status(
        500,
        r#"{"type":"error","error":{"type":"api_error","message":"boom"}}"#.into()
    )
);
one_arrival!(
    a_529_is_not_sent_again,
    MessagesFailure::Status(
        529,
        r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#.into()
    )
);
one_arrival!(
    a_400_is_not_sent_again,
    MessagesFailure::Status(
        400,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#.into()
    )
);
one_arrival!(
    a_disconnect_before_the_answer_is_not_sent_again,
    MessagesFailure::Disconnect
);
one_arrival!(
    a_disconnect_mid_stream_is_not_sent_again,
    MessagesFailure::DisconnectMidStream
);

// Given: an answer that is a tool call
// When: the host has the batch and waits
// Then: one request arrived, the call is handed to the host, and no request carries a tool result
//       (the SDK executed nothing and sent nothing more on its own)
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_is_handed_to_the_host_and_nothing_more_is_sent() {
    let rig = LiveRig::new().await;
    let response = rig
        .send(
            "run-tool",
            &first_turn(r#"go [call-tool:read:{"path":"fixture"}]"#),
        )
        .await
        .unwrap();
    rig.settle().await;
    assert!(
        response
            .message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. })),
        "the batch is the host's to run"
    );
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 1, "one permission, one attempt");
    assert!(requests.iter().all(|r| r.tool_results.is_empty()));
}

// Given: a service that refuses the credential the CLI sends
// When: one send is permitted
// Then: every request that arrived was refused (none was processed), at most three arrived (the
//       CLI refreshes the token once by itself and sends again, which no setting prevents), the
//       one refresh used the same synthetic credential family, and the host sees a failure
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_credential_costs_at_most_three_refused_arrivals() {
    let rig = LiveRig::new().await;
    rig.mock.oauth_revoke_messages();
    let outcome = rig.send("run-401", &first_turn("hello there")).await;
    rig.settle().await;
    assert!(
        matches!(
            outcome,
            Err(providers::ProviderError::Http { status: 401, .. })
        ),
        "{outcome:?}"
    );
    assert_eq!(
        providers::provider::claude_agent_sdk::live_sessions(),
        0,
        "the session that met the refusal is stopped, not kept for another send"
    );
    let arrived = rig.mock.requests().len();
    let refused = rig.mock.oauth_stats().unauthorized_messages as usize;
    assert_eq!(refused, arrived, "no arrival was processed");
    // The boundary exactly: the send and the CLI's two resends, after one token refresh.
    assert_eq!(arrived, 3, "{arrived}");
    assert_eq!(rig.mock.refresh_posts(), 1);
}

async fn signals_of_one_turn(rig: &LiveRig, run: &str) -> Vec<SdkSignal> {
    let mut receiver = subscribe_signals();
    rig.send(run, &first_turn("hello there")).await.unwrap();
    let mut seen = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        if event.run_id == run {
            seen.push(event.signal);
        }
    }
    seen
}

// Given: a service whose answer carries the plan window with the overage fields set
// When: one turn is served
// Then: the host is told, for that run, each overage field as reported (a false stays false, an
//       unreported field stays unobserved) and the models the turn called with their counts
#[tokio::test(flavor = "multi_thread")]
async fn the_overage_fields_and_the_models_of_a_turn_reach_the_host() {
    let rig = LiveRig::new().await;
    rig.mock.answer_with_headers(&[
        "anthropic-ratelimit-unified-status: allowed_warning",
        "anthropic-ratelimit-unified-reset: 4102444800",
        "anthropic-ratelimit-unified-representative-claim: five_hour",
        "anthropic-ratelimit-unified-overage-status: rejected",
        "anthropic-ratelimit-unified-overage-reset: 4102444800",
    ]);
    let seen = signals_of_one_turn(&rig, "run-sig").await;
    let window = seen.iter().find_map(|signal| match signal {
        SdkSignal::RateLimit {
            overage_status,
            overage_in_use,
            ..
        } => Some((overage_status.clone(), *overage_in_use)),
        _ => None,
    });
    assert_eq!(window, Some((Some("rejected".to_owned()), None)));
    let models = seen.iter().find_map(|signal| match signal {
        SdkSignal::ModelUsage { models } => models.clone(),
        _ => None,
    });
    let models = models.expect("the result carried the models of the turn");
    assert_eq!(models.len(), 1, "{models:?}");
    assert!(models[0].model.starts_with("claude-sonnet"), "{models:?}");
    assert!(models[0].input_tokens.is_some() && models[0].output_tokens.is_some());
}

// Given: a service that sends no overage header at all
// When: one turn is served
// Then: the CLI still reports a window with `is_using_overage: false` of its own making, and the
//       other overage fields stay unobserved: a false of that kind is not evidence that the
//       account's overflow is off, and the harness does not take it for one
#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_reports_no_overage_leaves_the_fields_but_the_cli_default_unobserved() {
    let rig = LiveRig::new().await;
    let seen = signals_of_one_turn(&rig, "run-quiet").await;
    let windows: Vec<_> = seen
        .iter()
        .filter_map(|signal| match signal {
            SdkSignal::RateLimit {
                is_using_overage,
                overage_in_use,
                overage_enabled,
                overage_status,
                ..
            } => Some((
                *is_using_overage,
                *overage_in_use,
                *overage_enabled,
                overage_status.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(windows, vec![(Some(false), None, None, None)], "{seen:?}");
    assert!(
        seen.iter()
            .any(|s| matches!(s, SdkSignal::ModelUsage { .. }))
    );
}

/// What reached the service, the optional start requests left out, counted by method, host and
/// path. Each test checks the exact sequence first.
fn inventory(rig: &LiveRig) -> Vec<String> {
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for entry in rig.mock.request_log() {
        if cfg!(target_os = "macos") && is_optional_start_request(&entry) {
            continue;
        }
        *counts
            .entry(format!("{} {} {}", entry.method, entry.host, entry.path))
            .or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(k, n)| format!("{k} x{n}"))
        .collect()
}

fn rejected(log: &[Logged], expected: &[Step]) -> bool {
    matches_sequence(log, expected, true).is_err()
}

// Given: the sequences the pinned darwin CLI makes, with the optional start requests in either
//        order or left out
// When: each is matched against its expected sequence, where they are allowed and where not
// Then: allowed, each matches; not allowed (Linux), only the one without them does
#[test]
fn the_known_sequences_match_with_their_optional_start_requests() {
    let observed_expired = vec![
        token_refresh(),
        profile_lookup(),
        profile_lookup(),
        settings(),
        policy_limits(),
        profile_lookup(),
        policy_limits(),
        settings(),
        messages(),
        messages(),
    ];
    assert_eq!(
        matches_sequence(&observed_expired, &two_turns_expired(), true),
        Ok(())
    );
    assert!(matches_sequence(&observed_expired, &two_turns_expired(), false).is_err());
    let without = vec![profile_lookup(), messages(), messages()];
    assert_eq!(matches_sequence(&without, &two_turns_fresh(), true), Ok(()));
    assert_eq!(
        matches_sequence(&without, &two_turns_fresh(), false),
        Ok(())
    );
    let failed = vec![profile_lookup(), policy_limits(), settings(), messages()];
    assert_eq!(matches_sequence(&failed, &one_send(), true), Ok(()));
}

// Given: the expired start with three settings requests over its two CLI processes (two in the
//        first, around its refresh and its second lookup)
// When: it is matched
// Then: it is refused
#[test]
fn three_settings_requests_over_two_starts_are_refused() {
    let log = vec![
        profile_lookup(),
        settings(),
        token_refresh(),
        profile_lookup(),
        settings(),
        profile_lookup(),
        settings(),
        messages(),
        messages(),
    ];
    assert!(rejected(&log, &two_turns_expired()));
}

// Given: one start with a settings request before its lookup and another after it
// When: it is matched
// Then: it is refused
#[test]
fn two_settings_requests_in_one_start_are_refused() {
    let log = vec![
        settings(),
        profile_lookup(),
        settings(),
        messages(),
        messages(),
    ];
    assert!(rejected(&log, &two_turns_fresh()));
}

// Given: a single send that failed, followed by another lookup and a settings request
// When: it is matched
// Then: it is refused
#[test]
fn requests_after_a_failed_send_are_refused() {
    let log = vec![profile_lookup(), messages(), profile_lookup(), settings()];
    assert!(rejected(&log, &one_send()));
}

// Given: requests that only look like the optional ones (another path below or beside them, the
//        same path on the platform host, another method), at the optional place
// When: each is matched
// Then: each is refused
#[test]
fn a_request_that_only_resembles_an_optional_one_is_refused() {
    for resembling in [
        logged(API_HOST, "GET", "/api/claude_code/settings_extra"),
        logged(API_HOST, "GET", "/api/claude_code/policy_limits/other"),
        logged("platform.claude.com", "GET", "/api/claude_code/settings"),
        logged(API_HOST, "POST", "/api/claude_code/settings"),
    ] {
        let log = vec![profile_lookup(), resembling.clone(), messages()];
        assert!(rejected(&log, &one_send()), "{resembling:?}");
    }
}

// Given: an optional request after the first Messages request, and one asked twice at its place
// When: each is matched
// Then: each is refused
#[test]
fn a_late_or_repeated_optional_request_is_refused() {
    assert!(rejected(
        &[profile_lookup(), messages(), settings()],
        &one_send()
    ));
    assert!(rejected(
        &[profile_lookup(), settings(), settings(), messages()],
        &one_send()
    ));
}

async fn two_turns(rig: &LiveRig, run: &str) {
    let first = first_turn("hello there");
    let answer = rig.send(run, &first).await.unwrap();
    let mut history = first;
    history.push(answer.message);
    history.push(LiveRig::text(Role::User, "and once more"));
    rig.send(run, &history).await.unwrap();
    rig.settle().await;
}

// Given: a session started on a valid credential, and one started on an expired one
// When: it serves a first turn and an ordinary follow-up
// Then: the whole of what reached the service is the credential's profile lookup once per start,
//       one Messages request per turn, and the one token refresh the expired start needs; the
//       organisation settings, policy limits and every other non-essential request are never
//       made, so none of their answers (a body, \`{}\`, 404) can cause a resend; on macOS the
//       darwin CLI may ask for the policy limits and the settings, each at most once at the start
//       of a CLI process and before its first turn, and the sequence is exactly the expected one
#[tokio::test(flavor = "multi_thread")]
async fn the_requests_of_a_start_and_of_each_turn_are_all_accounted_for() {
    let rig = LiveRig::new().await;
    two_turns(&rig, "run-inv").await;
    assert_sequence(&rig, &two_turns_fresh());
    assert_eq!(
        inventory(&rig),
        vec![
            "GET api.anthropic.com /api/oauth/profile x1",
            "POST api.anthropic.com /v1/messages x2",
        ]
    );
}

// Given: the credential is expired when the session starts
// When: it serves two turns
// Then: exactly one token refresh reaches the platform host, and three profile lookups the API host
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_credential_adds_exactly_one_token_refresh() {
    let rig = LiveRig::with(live_rig::RigSpec {
        expired: true,
        ..Default::default()
    })
    .await;
    two_turns(&rig, "run-inv-expired").await;
    assert_sequence(&rig, &two_turns_expired());
    let found = inventory(&rig);
    // The start looks the credential up (refused with the expired token), refreshes it once, and
    // looks it up again, the second time for the account check of the next attempt.
    assert_eq!(
        found,
        vec![
            "GET api.anthropic.com /api/oauth/profile x3",
            "POST api.anthropic.com /v1/messages x2",
            "POST platform.claude.com /v1/oauth/token x1",
        ]
    );
}

// ---- the measurement harness, through the product client ----------------------------------

use std::{os::unix::fs::PermissionsExt, time::Duration};

use providers::provider::claude_agent_sdk::measure::{
    budget::WINDOW,
    plan::{Ending, Harness, Pace, Report, Start},
    stop::{QuotaWarningPolicy, StopReason},
};
use serde_json::Value;

/// A harness over the rig's product client, with a private sheet directory of its own.
/// The shape of the Messages requests a failed rehearsal sent, for its failure message: per
/// request the tool names, the size of the system part and of each message (synthetic content
/// only; this rig has no real account).
fn wire_shapes(requests: &[mock::Recorded]) -> String {
    requests
        .iter()
        .map(|request| {
            let size = |value: &Value| value.to_string().len();
            let messages: Vec<usize> = request.body["messages"]
                .as_array()
                .map(|messages| messages.iter().map(size).collect())
                .unwrap_or_default();
            let heads: Vec<String> = request.body["messages"][0]["content"]
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .map(|block| {
                            let text = block["text"].as_str().unwrap_or_default();
                            format!(
                                "{}:{}",
                                text.len(),
                                text.chars().take(80).collect::<String>().replace('\n', "|")
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            format!(
                "[tools {:?} system {} messages {:?} first {:?} rest {}]",
                request.tools,
                size(&request.body["system"]),
                messages,
                heads,
                request
                    .body
                    .as_object()
                    .map(|body| body
                        .iter()
                        .filter(|(key, _)| !matches!(key.as_str(), "system" | "messages" | "tools"))
                        .map(|(key, value)| format!("{key}:{}", size(value)))
                        .collect::<Vec<_>>()
                        .join(","))
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn diagnose_first_pair(requests: &[mock::Recorded]) {
    let [a, b, ..] = requests else { return };
    let mut paths = Vec::new();
    mock::paths_that_differ("", &a.body, &b.body, &mut paths);
    eprintln!("A1/B1 differing paths: {paths:?}");
    // Sizes only, never dump request contents or profile data.
    let lengths = |blocks: &Value| {
        blocks
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| serde_json::to_vec(v).unwrap().len())
            .collect::<Vec<_>>()
    };
    for (side, request) in [("A1", a), ("B1", b)] {
        eprintln!("{side} prompt_bytes={}", request.prompt_bytes);
        for key in ["system", "tools", "messages"] {
            eprintln!("{side} {key}: {:?}", lengths(&request.body[key]));
        }
        for (i, message) in request.body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            eprintln!(
                "{side} messages[{i}].content: {:?}",
                lengths(&message["content"])
            );
        }
    }
}

async fn rehearse(rig: &LiveRig) -> (Report, tempfile::TempDir) {
    rehearse_with(rig, Default::default()).await
}

/// The CLI may prepend its own account reminder to the first fixture message.
/// Count neither this block nor its separator, even when only one session has it.
fn account_reminder(body: &Value, prompt: &[u8]) -> Option<std::ops::Range<usize>> {
    let first = &body["messages"][0];
    let [block, fixture] = first["content"].as_array()?.as_slice() else {
        return None;
    };
    if first["role"] != "user"
        || mock::email_reminder_address(block).is_none()
        || !fixture["text"].as_str()?.starts_with("#\nmarker: ")
    {
        return None;
    }
    let mut bytes = serde_json::to_vec(block).unwrap();
    bytes.push(b',');
    let start = prompt.windows(bytes.len()).position(|w| w == bytes)?;
    Some(start..start + bytes.len())
}

#[test]
fn only_the_sdk_account_reminder_is_free_and_it_still_breaks_the_wire_prefix() {
    let [mut plain, ..] = cli_requests();
    let fixture = "#\nmarker: first\n#\nmarker: second";
    plain["messages"][0]["content"] = fixture.into();
    let mut reminded = plain.clone();
    reminded["messages"][0]["content"] = serde_json::json!([
        mock::email_reminder("user@example.invalid"),
        {"type":"text", "text":fixture}
    ]);
    let a = mock::prompt_bytes(&plain, false);
    let b = mock::prompt_bytes(&reminded, false);
    let shared = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    assert!(host_prefix_broken(&plain, &reminded).is_some());
    assert!(shared < a.len());
    let total = mock::token_usage(a.len(), 0, None).0;
    let excluded = account_reminder(&reminded, &b);
    let (new, read, _) = mock::token_usage(b.len(), shared, excluded.clone());
    assert_eq!(new + read, total);
    assert!(read < total);
    assert_eq!(mock::token_usage(b.len(), b.len(), excluded), (0, total, 0));
    for body in [&plain, &reminded] {
        assert_eq!(
            mock::first_marker_line(body).as_deref(),
            Some("marker: first")
        );
    }
    let mut changed = mock::email_reminder("user@example.invalid");
    changed["text"] = changed["text"]
        .as_str()
        .unwrap()
        .replace("private", "public")
        .into();
    for block in [
        serde_json::json!({"type":"text", "text":"<system-reminder>\nother\n</system-reminder>\n"}),
        mock::email_reminder("user@example.com"),
        mock::email_reminder("two users@example.invalid"),
        changed,
    ] {
        reminded["messages"][0]["content"][0] = block;
        assert_eq!(
            account_reminder(&reminded, &mock::prompt_bytes(&reminded, false)),
            None
        );
    }
}

async fn rehearse_with(
    rig: &LiveRig,
    quota_warning: QuotaWarningPolicy,
) -> (Report, tempfile::TempDir) {
    let sheets = tempfile::tempdir().unwrap();
    std::fs::set_permissions(sheets.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let start = Start {
        began_at: std::time::SystemTime::now(),
        question_id: "question-0123456789abcdef".into(),
        store: rig.profile.dir.clone(),
        expected_account: rig.account.as_str().to_owned(),
        sheet_dir: sheets.path().to_path_buf(),
        window: WINDOW,
        native: false,
        repeat: false,
        extra_usage_off_confirmed: true,
        quota_warning,
    };
    rig.mock.exclude_from_usage(account_reminder);
    let driver = rig.driver();
    let armed = start.arm(&[]).unwrap();
    let report = Harness::new(
        armed,
        &driver,
        None,
        Pace {
            gap: Duration::ZERO,
        },
    )
    .run()
    .await;
    if matches!(
        report.ending,
        Ending::Stopped(StopReason::Unjudgeable | StopReason::UnjudgeableTwice)
    ) {
        let requests = rig.mock.requests();
        eprintln!(
            "unjudgeable rehearsal; requests: {}",
            wire_shapes(&requests)
        );
        diagnose_first_pair(&requests);
    }
    (report, sheets)
}

/// The blocks of `blocks` without the SDK's cache breakpoint, which sits at the top level of a
/// block and moves from request to request. A `cache_control` anywhere else (a tool's schema, a
/// block's own value) is input like any other and stays.
fn blocks_without_breakpoint(blocks: &Value) -> Value {
    let mut blocks = blocks.clone();
    for block in blocks.as_array_mut().into_iter().flatten() {
        if let Some(map) = block.as_object_mut() {
            map.remove("cache_control");
        }
    }
    blocks
}

/// A message as it counts for the wire prefix. Besides the breakpoint (above), one thing the CLI
/// itself does is made equal: the form of a `role: "system"` entry of `messages` (the host's
/// instructions never travel there, the client extracts them, so it is the CLI's own) and of a
/// `role: "user"` entry (its text is the host's, only its form is the CLI's): the text as a
/// plain string once later messages follow it and as one text block, the one that carries the
/// breakpoint, while it is the newest. Exactly those two forms of one text are the same message.
/// The text, the role, the position, `output_config` and every other attribute stay significant;
/// several blocks, another block type and a block with another attribute are not made equal to a
/// string; no other role is touched.
fn wire_message(message: &Value) -> Value {
    let mut message = message.clone();
    message["content"] = blocks_without_breakpoint(&message["content"]);
    if (message["role"] == "system" || message["role"] == "user")
        && let Some(text) = message["content"].as_str().map(str::to_owned)
    {
        message["content"] = serde_json::json!([{"type": "text", "text": text}]);
    }
    message
}

/// Why `next` is not a continuation of `previous` as far as the host owns the wire: the
/// instructions after the SDK's own billing header, the ordered tools, and the messages that
/// `previous` already carried, byte for byte (ignoring where the SDK put `cache_control` and the
/// two forms of the CLI's own system entry, see [`wire_message`]).
fn host_prefix_broken(previous: &Value, next: &Value) -> Option<String> {
    let rest = |body: &Value| {
        body["system"]
            .as_array()
            .map(|s| blocks_without_breakpoint(&Value::Array(s[1..].to_vec())))
    };
    if rest(previous) != rest(next) {
        return Some("the instructions after the billing header changed".into());
    }
    if previous["tools"] != next["tools"] {
        return Some("the tool catalog or its order changed".into());
    }
    let messages = |body: &Value| -> Vec<Value> {
        body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(wire_message)
            .collect()
    };
    let (old, new) = (messages(previous), messages(next));
    if new.len() < old.len() || new[..old.len()] != old[..] {
        return Some("a message the previous request carried was rewritten".into());
    }
    None
}

// Given: the whole measurement run by the harness through the product client in its live
//        configuration, against the stand-in whose cache is derived from the bytes it receives
// When: it ends
// Then: six upstream arrivals, in the order A1 B1 A2 B2 (A3 B3 together), the cache check and the
//       parallel pair passed, the follow-ups kept everything of their own session's previous
//       request on the wire (independently of any usage), and the other session's first input is
//       not the follow-up's prefix beyond the shared preamble
#[tokio::test(flavor = "multi_thread")]
async fn the_harness_through_the_product_client_passes_and_the_wire_keeps_each_sessions_prefix() {
    let rig = LiveRig::new().await;
    let (report, _sheets) = rehearse(&rig).await;
    assert_eq!(report.ending, Ending::Completed, "{report:?}");
    assert_eq!(report.cache_passed, Some(true));
    assert!(
        report
            .parallel
            .as_ref()
            .is_some_and(|p| p.completed && p.not_crossed)
    );
    // The third turns are judged on their own: both were computed, and each read its own
    // session's history past the first entry to the line of the previous request.
    let parallel = report.parallel.as_ref().unwrap();
    assert!(
        parallel.a_third_turn.is_some() && parallel.b_third_turn.is_some(),
        "{parallel:?}"
    );
    assert!(parallel.third_turns_hold(), "{parallel:?}");
    assert!(
        report.reclaimed,
        "every session was retired and confirmed gone"
    );
    let wire = rig.mock.requests();
    assert_eq!(wire.len(), 6, "one arrival per permission");
    // The live check names one model, one effort and one output limit: every one of the six
    // arrivals (A1 B1 A2 B2 and the parallel pair) carries exactly those, so a follow-up that
    // changed a setting could not pass as a rehearsal.
    for (n, request) in wire.iter().enumerate() {
        let body = &request.body;
        assert_eq!(body["model"], "claude-sonnet-5-6", "arrival {n}");
        assert_eq!(body["max_tokens"], MAX_OUTPUT_TOKENS, "arrival {n}");
        assert_eq!(body["output_config"]["effort"], "low", "arrival {n}");
        assert!(
            body["thinking"].get("budget_tokens").is_none(),
            "arrival {n}: {}",
            body["thinking"]
        );
    }
    let [a1, b1, a2, b2] = [&wire[0], &wire[1], &wire[2], &wire[3]];
    assert_eq!(host_prefix_broken(&a1.body, &a2.body), None);
    assert_eq!(host_prefix_broken(&b1.body, &b2.body), None);
    // The sessions are different runs: B's first request is not A's continuation.
    assert!(host_prefix_broken(&a1.body, &b2.body).is_some());
    // Check reuse of the full wire bytes, even those excluded from token accounting.
    assert!(a2.cached_bytes + 32 * mock::BYTES_PER_TOKEN >= a1.prompt_bytes);
    assert!(b2.cached_bytes + 32 * mock::BYTES_PER_TOKEN >= b1.prompt_bytes);
    // What B1 shared with A1 is far below that line: the preamble only.
    assert!(b1.cached_bytes + 32 * mock::BYTES_PER_TOKEN < b1.prompt_bytes);
    assert!(b1.cached_bytes > 0);
    // Each follow-up puts its cache breakpoint at or after the end of the request it continues,
    // so the whole previous input is before the breakpoint (the CLI moves it, it never leaves
    // the previous tail uncovered).
    let tail = |body: &Value| body["messages"].as_array().unwrap().len() - 1;
    let breakpoint = |body: &Value| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rposition(|message| {
                message["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b.get("cache_control").is_some()))
            })
            .expect("a cache breakpoint on a message")
    };
    for (previous, next) in [(a1, a2), (b1, b2)] {
        assert!(
            breakpoint(&next.body) >= tail(&previous.body),
            "the follow-up's breakpoint is before the previous request's tail"
        );
    }
    // The parallel follow-ups continue their own sessions too.
    let third: Vec<&mock::Recorded> = wire[4..].iter().collect();
    assert!(
        third
            .iter()
            .any(|r| host_prefix_broken(&a2.body, &r.body).is_none())
    );
    assert!(
        third
            .iter()
            .any(|r| host_prefix_broken(&b2.body, &r.body).is_none())
    );
    for previous in [a2, b2] {
        assert!(
            third
                .iter()
                .any(|r| host_prefix_broken(&previous.body, &r.body).is_none()
                    && breakpoint(&r.body) >= tail(&previous.body)),
            "a parallel follow-up keeps the previous tail before its breakpoint"
        );
    }
}

// Given: copies of a real follow-up with one thing each changed
// Then: the independent wire check names each (the check is able to fail)
#[tokio::test(flavor = "multi_thread")]
async fn the_wire_prefix_check_fails_for_each_kind_of_rewrite() {
    let rig = LiveRig::new().await;
    let prompt = "hello there";
    let first = first_turn(prompt);
    let answer = rig.send("run-prefix", &first).await.unwrap();
    let mut history = first;
    history.push(answer.message);
    history.push(LiveRig::text(Role::User, "and once more"));
    rig.send("run-prefix", &history).await.unwrap();
    let wire = rig.mock.requests();
    let (previous, next) = (&wire[0].body, &wire[1].body);
    assert_eq!(host_prefix_broken(previous, next), None);
    let mutate = |change: &dyn Fn(&mut Value)| {
        let mut body = next.clone();
        change(&mut body);
        host_prefix_broken(previous, &body)
    };
    assert!(mutate(&|b| b["system"][1]["text"] = "rewritten instructions".into()).is_some());
    assert!(
        mutate(&|b| b["tools"].as_array_mut().unwrap().reverse()).is_some()
            || previous["tools"].as_array().unwrap().len() < 2
    );
    assert!(mutate(&|b| b["tools"][0]["description"] = "another description".into()).is_some());
    // The earlier turn can be a string or blocks with an SDK reminder before the prompt.
    // Rewrite only the host text, preserving the wire form and any reminder.
    let rewrite_prompt = |b: &mut Value| {
        let text = match &mut b["messages"][0]["content"] {
            Value::Array(blocks) => {
                let block = blocks
                    .iter_mut()
                    .find(|block| block["type"] == "text" && block["text"] == prompt)
                    .expect("first user prompt");
                &mut block["text"]
            }
            content => content,
        };
        assert_eq!(text.as_str(), Some(prompt));
        *text = "a first message that changed".into();
    };
    assert!(mutate(&rewrite_prompt).is_some());
    assert!(mutate(&|b| b["messages"] = Value::Array(Vec::new())).is_some());
}

/// The wire of the requests of a 5.x model, as the pinned CLI sends them. Its own `# Environment`
/// entry is a `role: "system"` message with an `output_config`, and a user turn is a message of
/// one text block; the newest message carries the cache breakpoint on its block and is a block,
/// a message that later ones follow is a plain string. Returns three requests of one session:
/// the first ends at the system entry, the second continues it with a tool call, its result and
/// a user turn, the third adds an answer and a second user turn after the first one.
fn cli_requests() -> [Value; 3] {
    let text = "# Environment\nYou are powered by the model named Sonnet 5.6.";
    let head = |messages: Vec<Value>| {
        serde_json::json!({
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cch=1"},
                {"type": "text", "text": "SDK preamble", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "The host's instructions."},
            ],
            "tools": [{
                "name": "mcp__evorch__read",
                "description": "Read a file",
                "input_schema": {"type": "object", "properties": {"cache_control": {"description": "a schema key"}}},
            }],
            "messages": messages,
        })
    };
    let first_user = serde_json::json!({"role": "user", "content": [
        {"type": "text", "text": "context"}, {"type": "text", "text": "hello"}]});
    let system = |content: Value| serde_json::json!({"role": "system", "output_config": {"effort": "low"}, "content": content});
    let breakpoint = serde_json::json!({"type": "ephemeral"});
    let call = serde_json::json!({"role": "assistant", "content": [
        {"type": "tool_use", "id": "toolu_1", "name": "mcp__evorch__read", "input": {"path": "a"}}]});
    let result = serde_json::json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": "contents of a"}]});
    let answer =
        serde_json::json!({"role": "assistant", "content": [{"type": "text", "text": "done"}]});
    let user_turn = |content: Value| serde_json::json!({"role": "user", "content": content});
    let newest = |text: &str| serde_json::json!([{"type": "text", "text": text, "cache_control": breakpoint}]);
    [
        head(vec![
            first_user.clone(),
            system(
                serde_json::json!([{"type": "text", "text": text, "cache_control": breakpoint}]),
            ),
        ]),
        head(vec![
            first_user.clone(),
            system(text.into()),
            call.clone(),
            result.clone(),
            user_turn(newest("and once more")),
        ]),
        head(vec![
            first_user,
            system(text.into()),
            call,
            result,
            user_turn("and once more".into()),
            answer,
            user_turn(newest("and a third time")),
        ]),
    ]
}

// Given: the three requests the pinned CLI sends for a 5.x model, which differ in the form of
//        its own system entry and of a user turn once it is history, and in where the cache
//        breakpoint sits, and copies of them with one thing each changed
// When: the independent wire check and the stand-in's derived cache look at them
// Then: the representation differences alone pass in both and the whole previous input counts
//       as a cache prefix; every other change fails the wire check, and the cache prefix ends
//       at the changed part (also for a change of one character, which the 32-token tolerance
//       of the cache numbers would hide)
#[test]
fn the_cli_may_change_the_form_of_a_text_message_and_nothing_else_may_change() {
    let [first, second, third] = cli_requests();
    let derived = |body: &Value| mock::prompt_bytes(body, false);
    let shared = |a: &Value, b: &Value| {
        derived(a)
            .iter()
            .zip(&derived(b))
            .take_while(|(x, y)| x == y)
            .count()
    };
    for (previous, next, form) in [
        (
            &first,
            &second,
            "the system entry as a block, then as a string",
        ),
        (&second, &third, "a user turn as a block, then as a string"),
    ] {
        assert_eq!(host_prefix_broken(previous, next), None, "{form}");
        assert_eq!(
            shared(previous, next),
            derived(previous).len(),
            "{form}: the form alone costs no cache"
        );
    }
    // Where message `k` starts in the derived input of `body`, and where it ends.
    let span = |body: &Value, k: usize| {
        let upto = |n: usize| {
            let mut head = body.clone();
            head["messages"] = Value::Array(body["messages"].as_array().unwrap()[..n].to_vec());
            derived(&head).len()
        };
        (upto(k), upto(k + 1))
    };

    // Which part a change is in: the instructions or tools, or message `k` of the previous input.
    enum In {
        Instructions,
        Message(usize),
    }
    type Change = Box<dyn Fn(&mut Value)>;
    let text = "# Environment\nYou are powered by the model named Sonnet 5.6.";
    // (what changed, which pair, the change, where it is)
    let cases: Vec<(&str, usize, Change, In)> = vec![
        (
            "one character of the system entry's text",
            0,
            Box::new(|b| {
                b["messages"][1]["content"] =
                    "# Environment\nYou are powered by the model named Sonnet 5.7.".into()
            }),
            In::Message(1),
        ),
        (
            "the role of the system entry",
            0,
            Box::new(|b| b["messages"][1]["role"] = "user".into()),
            In::Message(1),
        ),
        (
            "the output_config of the system entry",
            0,
            Box::new(|b| b["messages"][1]["output_config"]["effort"] = "high".into()),
            In::Message(1),
        ),
        (
            "a block added to the system entry",
            0,
            Box::new(move |b| {
                b["messages"][1]["content"] = serde_json::json!([{"type": "text", "text": text}, {"type": "text", "text": "more"}]);
            }),
            In::Message(1),
        ),
        (
            "an attribute on the system entry's block",
            0,
            Box::new(move |b| {
                b["messages"][1]["content"] =
                    serde_json::json!([{"type": "text", "text": text, "citations": null}]);
            }),
            In::Message(1),
        ),
        (
            "a message dropped",
            0,
            Box::new(|b| {
                b["messages"].as_array_mut().unwrap().remove(0);
            }),
            In::Message(0),
        ),
        (
            "two messages reordered",
            0,
            Box::new(|b| b["messages"].as_array_mut().unwrap().swap(0, 1)),
            In::Message(0),
        ),
        (
            "the host's first message",
            0,
            Box::new(|b| b["messages"][0]["content"][1]["text"] = "hullo".into()),
            In::Message(0),
        ),
        (
            "the host's instructions",
            0,
            Box::new(|b| b["system"][2]["text"] = "The host's instructions!".into()),
            In::Instructions,
        ),
        (
            "the tool schema's value named cache_control",
            0,
            Box::new(|b| {
                b["tools"][0]["input_schema"]["properties"]["cache_control"]["description"] =
                    "another".into()
            }),
            In::Instructions,
        ),
        (
            "one character of a user turn, string for block",
            1,
            Box::new(|b| b["messages"][4]["content"] = "and once mor3".into()),
            In::Message(4),
        ),
        (
            "two text blocks of a user turn for its string",
            1,
            Box::new(|b| {
                b["messages"][4]["content"] = serde_json::json!([
                    {"type": "text", "text": "and once"}, {"type": "text", "text": " more"}]);
            }),
            In::Message(4),
        ),
        (
            "an attribute on the block of a user turn",
            1,
            Box::new(|b| {
                b["messages"][4]["content"] = serde_json::json!([{"type": "text", "text": "and once more", "citations": null}]);
            }),
            In::Message(4),
        ),
        (
            "the tool result's text",
            1,
            Box::new(|b| b["messages"][3]["content"][0]["content"] = "contents of b".into()),
            In::Message(3),
        ),
        (
            "the tool result's call id",
            1,
            Box::new(|b| b["messages"][3]["content"][0]["tool_use_id"] = "toolu_2".into()),
            In::Message(3),
        ),
        (
            "the order of the call and its result",
            1,
            Box::new(|b| b["messages"].as_array_mut().unwrap().swap(2, 3)),
            In::Message(2),
        ),
        (
            "a message added in the middle",
            1,
            Box::new(|b| {
                b["messages"].as_array_mut().unwrap().insert(
                    2,
                    serde_json::json!({"role": "user", "content": "inserted"}),
                );
            }),
            In::Message(2),
        ),
        (
            "the role of a user turn",
            1,
            Box::new(|b| b["messages"][4]["role"] = "assistant".into()),
            In::Message(4),
        ),
    ];
    let requests = [(&first, &second), (&second, &third)];
    for (what, pair, change, place) in &cases {
        let (previous, next) = requests[*pair];
        let mut changed = next.clone();
        change(&mut changed);
        assert!(
            host_prefix_broken(previous, &changed).is_some(),
            "the wire check passed a change of {what}"
        );
        let kept = shared(previous, &changed);
        assert!(
            kept < derived(previous).len(),
            "the cache prefix covers a change of {what}"
        );
        match place {
            In::Instructions => {
                assert!(kept < span(previous, 0).0, "{what}: kept {kept}");
            }
            In::Message(k) => {
                let (start, end) = span(previous, *k);
                assert!(
                    kept >= start && kept < end,
                    "{what}: kept {kept}, message {k} spans {start}..{end}"
                );
            }
        }
    }
    // The text in a string and the same text in one block are the same message, the CLI's own
    // choice of form; the same text in two blocks is not.
    let one = |content: Value| serde_json::json!({"role": "user", "content": content});
    let with = |message: Value| {
        let mut body = first.clone();
        body["messages"] = Value::Array(vec![message]);
        body
    };
    let blocks = |parts: &[&str]| -> Value {
        Value::Array(
            parts
                .iter()
                .map(|p| serde_json::json!({"type": "text", "text": p}))
                .collect(),
        )
    };
    assert_eq!(
        host_prefix_broken(&with(one("ab".into())), &with(one(blocks(&["ab"])))),
        None
    );
    assert!(host_prefix_broken(&with(one("ab".into())), &with(one(blocks(&["a", "b"])))).is_some());
    assert_ne!(
        derived(&with(one("ab".into()))),
        derived(&with(one(blocks(&["a", "b"]))))
    );
    // A message of another role keeps its form: an assistant string is not an assistant block.
    let assistant = |content: Value| serde_json::json!({"role": "assistant", "content": content});
    assert!(
        host_prefix_broken(
            &with(assistant("ab".into())),
            &with(assistant(blocks(&["ab"])))
        )
        .is_some()
    );
    assert_ne!(
        derived(&with(assistant("ab".into()))),
        derived(&with(assistant(blocks(&["ab"]))))
    );
}

// Given: the answer to the second call is a 429 and then the stand-in is watched for a while
// Then: the harness ended at it, and no request arrived after it, however long it waits
#[tokio::test(flavor = "multi_thread")]
async fn a_429_through_the_product_client_ends_the_measurement_with_no_later_arrival() {
    let rig = LiveRig::new().await;
    rig.mock.rate_limit_response(2);
    let (report, _sheets) = rehearse(&rig).await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::RateLimited));
    assert_eq!(rig.mock.requests().len(), 2);
    rig.settle().await;
    assert_eq!(
        rig.mock.requests().len(),
        2,
        "nothing arrived after the stop"
    );
    assert_eq!(report.calls.len(), 2);
}

// Given: a service that reports the overflow as in use
// Then: the first call's signal ends the measurement; one arrival only
#[tokio::test(flavor = "multi_thread")]
async fn an_overage_signal_through_the_product_client_ends_the_measurement_at_the_first_call() {
    let rig = LiveRig::new().await;
    rig.mock.answer_with_headers(&[
        "anthropic-ratelimit-unified-status: allowed",
        "anthropic-ratelimit-unified-overage-status: allowed",
        "anthropic-ratelimit-unified-overage-in-use: true",
    ]);
    let (report, _sheets) = rehearse(&rig).await;
    assert!(
        matches!(report.ending, Ending::Stopped(StopReason::Overage(_))),
        "{:?}",
        report.ending
    );
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 1);
}

// Given: a service that reports the ordinary window as nearly used and nothing about overage
// Then: the first call's notice alone ends the measurement; one arrival only, however long it waits
#[tokio::test(flavor = "multi_thread")]
async fn a_quota_warning_alone_through_the_product_client_ends_the_measurement_at_the_first_call() {
    let rig = LiveRig::new().await;
    rig.mock.answer_with_headers(&[
        "anthropic-ratelimit-unified-status: allowed_warning",
        "anthropic-ratelimit-unified-reset: 4102444800",
        "anthropic-ratelimit-unified-representative-claim: five_hour",
        // What makes the CLI report the window as `allowed_warning`: the 5-hour window is past
        // its warning threshold. No overage header of any kind.
        "anthropic-ratelimit-unified-5h-utilization: 0.91",
        "anthropic-ratelimit-unified-5h-reset: 4102444800",
        "anthropic-ratelimit-unified-5h-surpassed-threshold: 0.9",
    ]);
    let (report, _sheets) = rehearse(&rig).await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::QuotaWarning));
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 1);
}

// Given: a service that reports the 7-day window past a warning threshold (14 % used, as the
//        header says) and an overage that is rejected
// When: the harness runs through the product client, with and without the person's choice to
//       record warnings
// Then: by default it ends at the first call with one arrival; with the choice all six calls are
//       made, and each call's record on the sheet holds the window, the fraction used and the
//       reset exactly as the CLI forwarded them from the service's headers
#[tokio::test(flavor = "multi_thread")]
async fn a_warning_is_recorded_with_its_window_when_chosen_and_stops_otherwise() {
    let headers: &[&str] = &[
        "anthropic-ratelimit-unified-status: allowed",
        "anthropic-ratelimit-unified-reset: 4102444800",
        "anthropic-ratelimit-unified-representative-claim: seven_day",
        "anthropic-ratelimit-unified-overage-status: rejected",
        "anthropic-ratelimit-unified-7d-utilization: 0.14",
        "anthropic-ratelimit-unified-7d-reset: 4102444800",
        "anthropic-ratelimit-unified-7d-surpassed-threshold: 0.1",
    ];
    let rig = LiveRig::new().await;
    rig.mock.answer_with_headers(headers);
    let (report, _sheets) = rehearse(&rig).await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::QuotaWarning));
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 1);

    let rig = LiveRig::new().await;
    rig.mock.answer_with_headers(headers);
    let (report, sheets) = rehearse_with(&rig, QuotaWarningPolicy::Record).await;
    assert_eq!(report.ending, Ending::Completed, "{report:?}");
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 6);
    let sheet =
        std::fs::read_to_string(sheets.path().join("question-0123456789abcdef.jsonl")).unwrap();
    let records: Vec<Value> = sheet
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect();
    assert_eq!(records[0]["quota_warning"], "record");
    let results: Vec<_> = records.iter().filter(|r| r["record"] == "result").collect();
    assert_eq!(results.len(), 6);
    // The CLI reports a window when it changes: the first call of each session carries the
    // notice, a follow-up with no new one leaves it unobserved (never taken for "no warning").
    let mut with_notice = 0;
    for result in results {
        let seen = &result["observed"];
        match seen["quota_status"].as_str() {
            Some(status) => {
                with_notice += 1;
                assert_eq!(status, "allowed_warning", "{result}");
                assert_eq!(seen["quota_window"], "seven_day", "{result}");
                assert_eq!(seen["quota_utilization"], 0.14, "{result}");
                assert_eq!(seen["quota_resets_at"], 4_102_444_800.0_f64, "{result}");
                assert_eq!(seen["overage_status"], "rejected", "{result}");
            }
            None => assert!(
                result["not_observed"]
                    .as_array()
                    .unwrap()
                    .contains(&Value::from("rate_limit_window")),
                "{result}"
            ),
        }
    }
    assert!(with_notice >= 2, "the first call of each session has one");
}

// Given: the same warning, with the choice to record it, and the window rejected at the end
// Then: the rejection ends the measurement at its call, with one arrival
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_window_stops_even_when_warnings_are_recorded() {
    let rig = LiveRig::new().await;
    rig.mock.answer_with_headers(&[
        "anthropic-ratelimit-unified-status: rejected",
        "anthropic-ratelimit-unified-reset: 4102444800",
        "anthropic-ratelimit-unified-representative-claim: five_hour",
    ]);
    let (report, _sheets) = rehearse_with(&rig, QuotaWarningPolicy::Record).await;
    assert!(
        matches!(report.ending, Ending::Stopped(_)),
        "{:?}",
        report.ending
    );
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 1);
}

// Given: a refused credential at the first call, and at the first follow-up
// Then: the harness ends there; every arrival was refused; the arrivals are the send and exactly
//       the two resends the harness counts apart (three), after one token refresh; none arrives
//       after the refusal however long the stand-in is watched; the attempts left only count
//       the sends reserved (the resends are no attempts) and never more than six were sent
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_credential_through_the_product_client_ends_the_measurement_and_its_resends_are_counted_apart()
 {
    for (case, first_refused) in [("the first call", 1), ("a follow-up", 3)] {
        let rig = LiveRig::new().await;
        rig.mock.oauth_revoke_messages_from(first_refused);
        let (report, _sheets) = rehearse(&rig).await;
        assert_eq!(
            report.ending,
            Ending::Stopped(StopReason::Unauthorized),
            "{case}"
        );
        rig.settle().await;
        let arrived = rig.mock.requests().len();
        // The calls before the refusal were processed (one arrival each), the refused one
        // arrived three times.
        assert_eq!(arrived, (first_refused - 1) + 3, "{case}");
        assert_eq!(
            rig.mock.oauth_stats().unauthorized_messages as usize,
            3,
            "{case}"
        );
        // The host confirmed one refusal; the resends are a pinned maximum, not what arrived
        // (the stand-in's own count above is the only count).
        assert_eq!(report.refusals_confirmed, 1, "{case}");
        assert_eq!(report.resends_max_expected, 2, "{case}");
        assert!(
            arrived
                <= 1 + usize::try_from(report.resends_max_expected).unwrap() + (first_refused - 1),
            "{case}"
        );
        assert_eq!(
            usize::try_from(6 - report.sdk_left).unwrap(),
            first_refused,
            "{case}: the sends reserved, the resends are no attempts"
        );
        assert!(report.reclaimed, "{case}");
    }
}

// Given: a refused credential for both sides of the parallel pair
// Then: the measurement ends, the two sides were sent (both stay in the denominator), no more
//       than the three arrivals of each side reached the service, and none came after
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_of_both_parallel_sides_costs_at_most_six_refused_arrivals_and_ends_it() {
    let rig = LiveRig::new().await;
    rig.mock.oauth_revoke_messages_from(5);
    let (report, _sheets) = rehearse(&rig).await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::Unauthorized));
    rig.settle().await;
    let arrived = rig.mock.requests().len();
    let in_parallel = arrived - 4;
    assert!((2..=6).contains(&in_parallel), "{in_parallel}");
    // Two refusals confirmed, and at most four resends: a maximum. What reached the service
    // (the stand-in's count) is only checked against it, never taken from it.
    assert_eq!(report.refusals_confirmed, 2);
    assert_eq!(report.resends_max_expected, 4);
    assert!(in_parallel <= 2 + usize::try_from(report.resends_max_expected).unwrap());
    assert_eq!(report.sdk_left, 0, "all six sends were reserved");
    rig.settle().await;
    assert_eq!(
        rig.mock.requests().len(),
        arrived,
        "nothing after the refusal"
    );
}

// Given: the product client in its live configuration, and a start that fails each check: another
//        account than the one the run is bound to, a login that is not a plan login, the
//        overflow reported on, and a store others can open
// When: a first turn is sent
// Then: it fails before any input is handed over: no Messages request arrived and no session
//       lives (P2-WIRE, P2-READY)
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_fails_a_check_hands_nothing_over_through_the_product_client() {
    use std::os::unix::fs::PermissionsExt;
    let other = providers::provider::claude_agent_sdk::AccountId::of_uuids("somebody", "else");
    type Spoil = Box<dyn Fn(&LiveRig)>;
    let cases: Vec<(&str, live_rig::RigSpec, Spoil)> = vec![
        (
            "another account than the run is bound to",
            live_rig::RigSpec {
                expected: Some(other),
                ..Default::default()
            },
            Box::new(|_| {}),
        ),
        (
            "a login that is not a plan login",
            live_rig::RigSpec {
                subscription: "api",
                ..Default::default()
            },
            Box::new(|_| {}),
        ),
        (
            "the overflow reported on",
            live_rig::RigSpec::default(),
            Box::new(|rig| {
                rig.mock
                    .oauth_profile(rig.profile.service_profile(serde_json::json!(true)));
            }),
        ),
        (
            "a store others can open",
            live_rig::RigSpec::default(),
            Box::new(|rig| {
                std::fs::set_permissions(&rig.profile.dir, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }),
        ),
    ];
    for (case, spec, spoil) in cases {
        let rig = LiveRig::with(spec).await;
        spoil(&rig);
        let outcome = rig.send("run-refused", &first_turn("hello there")).await;
        assert!(outcome.is_err(), "{case}: the start was accepted");
        assert_eq!(rig.mock.requests().len(), 0, "{case}");
        assert_eq!(
            providers::provider::claude_agent_sdk::live_sessions(),
            0,
            "{case}"
        );
    }
}

// Given: a service whose profile answer lacks the overflow item altogether
// When: a first turn is sent
// Then: the start is accepted. This is the known limit of the start check (the CLI turns a missing
//       item into `false` before the host reads it): the person's confirmation on the contract
//       screen at the time of the allowance is what stands for it, not this check. The test keeps
//       the limit visible: if the CLI starts to tell the two apart, it fails and the plan is re-read.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_overflow_item_is_accepted_which_is_the_known_limit_of_the_start_check() {
    let rig = LiveRig::new().await;
    let mut profile = rig.profile.service_profile(serde_json::json!(false));
    profile["organization"]
        .as_object_mut()
        .unwrap()
        .remove("has_extra_usage_enabled");
    rig.mock.oauth_profile(profile);
    rig.send("run-missing", &first_turn("hello there"))
        .await
        .expect("accepted: the CLI reports the missing item as false");
    assert_eq!(rig.mock.requests().len(), 1);
}

// Given: a credential that is expired when the measurement starts, and the same credential
//        under the product's own launch
// When: the harness sends its first call
// Then: the measured start stops before any input is handed over: no Messages request arrived
//       (the refresh itself is the one request of the platform host), and the sessions are gone;
//       the product launch (the positive control) refreshes, starts again and does send
#[tokio::test(flavor = "multi_thread")]
async fn a_measurement_start_that_needs_a_refresh_sends_nothing() {
    let rig = LiveRig::with(live_rig::RigSpec {
        expired: true,
        ..Default::default()
    })
    .await;
    let (report, _sheets) = rehearse(&rig).await;
    assert!(matches!(report.ending, Ending::Stopped(_)), "{report:?}");
    assert_eq!(rig.mock.requests().len(), 0, "no Messages request");
    assert_eq!(rig.mock.refresh_posts(), 1);
    assert!(report.reclaimed);
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
    // The positive control: the product's own launch sends after its refresh.
    let control = LiveRig::with(live_rig::RigSpec {
        expired: true,
        ..Default::default()
    })
    .await;
    control
        .send("run-control", &first_turn("hello there"))
        .await
        .unwrap();
    assert_eq!(control.mock.requests().len(), 1);
}

// Given: the host's own input: instructions, a three-tool catalog in a chosen order, a first
//        turn that makes the model call a tool, the tool's result, and then an ordinary follow-up
// When: they go through the product client in its live configuration against the cache-deriving stand-in
// Then: the wire carries the host's instructions, the catalog in the host's order with the
//       host's descriptions and schemas, the host's first message; the result goes back under
//       the id of the call the model made, with the host's text; and the follow-up keeps the
//       previous request whole and is served from the cache by its input (the previous input
//       within 32 tokens)
#[tokio::test(flavor = "multi_thread")]
async fn the_wire_carries_the_hosts_input_and_catalog_and_a_tool_result_keeps_its_call() {
    use providers::{ProviderClient as _, ToolResultContent, ToolSpec};
    let rig = LiveRig::new().await;
    let tool = |name: &str, description: &str| ToolSpec {
        name: name.into(),
        description: description.into(),
        description_overridden: false,
        codex_nullable_closed_v1: false,
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string", "description": format!("for {name}")}},
            "required": ["path"]
        }),
    };
    let catalog = vec![
        tool("write", "Write a file of the fixture"),
        tool("list", "List the files of the fixture"),
        tool("read", "Read a file of the fixture"),
    ];
    let send = |conversation: Vec<providers::Message>| {
        let mut request = LiveRig::request("run-catalog", &conversation);
        request.tools = catalog.clone();
        let client = &rig.client;
        let auth = rig.auth.clone();
        async move { client.send(&auth, &request).await.unwrap() }
    };
    let first = first_turn(r#"go [call-tool:write:{"path":"fixture"}]"#);
    let called = send(first.clone()).await;
    let call_id = called
        .message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } => {
                assert!(name.ends_with("write"), "{name}");
                Some(id.clone())
            }
            _ => None,
        })
        .expect("the model called a tool");
    let mut history = first;
    history.push(called.message);
    history.push(providers::Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: call_id.clone(),
            content: vec![ToolResultContent::Text {
                text: "written: fixture".into(),
            }],
            is_error: false,
        }],
    });
    let done = send(history.clone()).await;
    history.push(done.message);
    history.push(LiveRig::text(Role::User, "and once more"));
    send(history).await;

    let wire = rig.mock.requests();
    assert_eq!(wire.len(), 3);
    for request in &wire {
        // The whole catalog of the host, once each, in the order the pinned Claude Code puts
        // the tools of an MCP server on the wire (by name; the same on every request), each
        // with the host's description and schema.
        let mut expected: Vec<&ToolSpec> = catalog.iter().collect();
        expected.sort_by(|x, y| x.name.cmp(&y.name));
        assert_eq!(
            request.tools,
            expected
                .iter()
                .map(|t| format!("mcp__evorch__{}", t.name))
                .collect::<Vec<_>>()
        );
        for (wire_tool, host_tool) in request.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&expected)
        {
            assert_eq!(wire_tool["description"], host_tool.description.as_str());
            assert_eq!(
                wire_tool["input_schema"]["required"],
                host_tool.input_schema["required"]
            );
            assert_eq!(
                wire_tool["input_schema"]["properties"],
                host_tool.input_schema["properties"]
            );
        }
        // The host's instructions follow the SDK's billing header.
        let system = request.body["system"].as_array().unwrap();
        assert!(
            system[1..].iter().any(|block| block["text"]
                .as_str()
                .is_some_and(|t| t.contains(live_rig::SYSTEM))),
            "{system:?}"
        );
    }
    assert_eq!(
        wire[0].body["messages"][0]["content"]
            .to_string()
            .matches("call-tool:write")
            .count(),
        1,
        "the host's first message is the first message"
    );
    // The result went back under the call's own id with the host's text, once.
    assert!(wire[0].tool_results.is_empty());
    assert_eq!(wire[1].tool_results.len(), 1);
    assert_eq!(wire[1].tool_results[0].id, call_id);
    // The SDK appends its own reminder to a result; the host's text leads, once.
    assert!(wire[1].tool_results[0].text.starts_with("written: fixture"));
    assert_eq!(
        wire[1].tool_results[0]
            .text
            .matches("written: fixture")
            .count(),
        1
    );
    assert!(!wire[1].tool_results[0].is_error);
    assert_eq!(
        wire[2].tool_results.len(),
        1,
        "kept in the history, not sent again as a new one"
    );
    assert_eq!(wire[2].tool_results[0].id, call_id);
    // The follow-up continues the previous request and reuses its input by the bytes.
    assert_eq!(host_prefix_broken(&wire[1].body, &wire[2].body), None);
    assert_eq!(host_prefix_broken(&wire[0].body, &wire[1].body), None);
    assert!(wire[2].cached_bytes + 32 * mock::BYTES_PER_TOKEN >= wire[1].prompt_bytes);
    assert!(wire[1].cached_bytes + 32 * mock::BYTES_PER_TOKEN >= wire[0].prompt_bytes);
}

// Given: the two sessions of a parallel pair, and the first side's answer held at the stand-in
// When: the harness sends the pair through the product client
// Then: the second side's request reaches the stand-in while the first one's answer is still
//       held (the host really sends both before either is answered), and the pair is reported
//       as completed and not crossed with its upstream overlap unconfirmed, never as a pass
//       (the stand-in's order says nothing of how the service would process them)
#[tokio::test(flavor = "multi_thread")]
async fn both_parallel_requests_reach_the_service_before_either_is_answered() {
    let rig = LiveRig::new().await;
    rig.mock.hold_response(5);
    let rehearsal = rehearse(&rig);
    tokio::pin!(rehearsal);
    tokio::select! {
        () = rig.mock.wait_requests(6) => rig.mock.release(),
        (report, _) = &mut rehearsal => panic!(
            "rehearsal ended before the sixth arrival while holding the fifth reply ({} arrivals): {report:?}",
            rig.mock.requests().len()
        ),
    }
    let (report, sheets) = rehearsal.await;
    assert_eq!(report.ending, Ending::Completed, "{report:?}");
    let parallel = report.parallel.as_ref().expect("the pair was sent");
    assert!(parallel.completed && parallel.not_crossed, "{parallel:?}");
    assert_eq!(
        parallel.upstream_overlap,
        providers::provider::claude_agent_sdk::measure::plan::UpstreamOverlap::Unconfirmed
    );
    assert!(parallel.third_turns_hold(), "{parallel:?}");
    let sheet =
        std::fs::read_to_string(sheets.path().join("question-0123456789abcdef.jsonl")).unwrap();
    assert!(sheet.contains(r#""upstream_overlap":"unconfirmed""#));
}

// Given: one of two runs whose session's retirement cannot confirm the tree gone (its process
//        table cannot be read), the other's retirement fine, and the session table empty after
//        both ended
// When: the harness ends the measurement
// Then: the retirement result of that run reaches the harness: the measurement is reported as
//       not confirmed gone, with that run named, in the report and in the sheet, though no
//       session is left in the table (an empty table is not a confirmation)
#[tokio::test(flavor = "multi_thread")]
async fn a_retirement_that_cannot_confirm_is_reported_though_the_session_table_is_empty() {
    use providers::provider::claude_agent_sdk::{
        ProcSource, ProcStat, live_sessions, retire_with_proc_source_for_tests,
    };
    struct Blind;
    impl ProcSource for Blind {
        fn pids(&self) -> Result<Vec<u32>, String> {
            Err("the process table cannot be read".into())
        }
        fn stat(&self, _: u32) -> Result<Option<ProcStat>, String> {
            Err("the process table cannot be read".into())
        }
        fn ns_pids(&self, _: u32) -> Result<Option<Vec<u32>>, String> {
            Err("the process table cannot be read".into())
        }
    }
    let rig = LiveRig::new().await;
    retire_with_proc_source_for_tests(Some(("stage2-1-B".into(), std::sync::Arc::new(Blind))));
    let (report, sheets) = rehearse(&rig).await;
    retire_with_proc_source_for_tests(None);
    assert_eq!(
        report.ending,
        Ending::Completed,
        "{report:?}\nfirst requests: {}",
        wire_shapes(&rig.mock.requests())
    );
    assert_eq!(live_sessions(), 0, "the table is empty");
    assert!(!report.reclaimed, "an empty table is not a confirmation");
    let sheet =
        std::fs::read_to_string(sheets.path().join("question-0123456789abcdef.jsonl")).unwrap();
    let reclaimed: Vec<Value> = sheet
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|r| r["record"] == "reclaimed")
        .collect();
    assert_eq!(reclaimed.len(), 1, "{reclaimed:?}");
    assert_eq!(reclaimed[0]["confirmed"], false);
    assert_eq!(
        reclaimed[0]["unconfirmed"],
        serde_json::json!(["stage2-1-B"])
    );
}

// Given: a credential refused once and accepted when the CLI sent the call again, at the first
//        call and at a follow-up (the stand-in refuses one request by its number and tells the
//        harness nothing)
// When: the harness runs through the product client
// Then: the host observes the refusal from the CLI's own typed notice, ends the whole measurement
//       at that call although the call succeeded, and nothing arrives after it: the stand-in saw
//       the refused request and the one that went through, and no more, however long it waits
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_the_cli_recovered_from_ends_the_measurement_and_a_later_success_does_not_undo_it()
 {
    for (case, refused_ordinal) in [("the first call", 1), ("a follow-up", 3)] {
        let rig = LiveRig::new().await;
        rig.mock.oauth_revoke_message_once(refused_ordinal);
        let (report, sheets) = rehearse(&rig).await;
        assert_eq!(
            report.ending,
            Ending::Stopped(StopReason::RefusedAndResent),
            "{case}"
        );
        rig.settle().await;
        // The calls before it, the refused request, and the one the CLI sent again.
        assert_eq!(rig.mock.requests().len(), refused_ordinal + 1, "{case}");
        assert_eq!(rig.mock.oauth_stats().unauthorized_messages, 1, "{case}");
        assert_eq!(report.refusals_confirmed, 1, "{case}");
        assert_eq!(report.calls.len(), refused_ordinal, "{case}");
        let sheet =
            std::fs::read_to_string(sheets.path().join("question-0123456789abcdef.jsonl")).unwrap();
        let results: Vec<Value> = sheet
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|r| r["record"] == "result")
            .collect();
        let last = results.last().unwrap();
        assert_eq!(last["outcome"], "completed", "{case}: the call did succeed");
        assert_eq!(last["refusal"], "retried_401", "{case}");
        assert_eq!(
            last["observed"]["retry_notice"]["error_status"], 401,
            "{case}"
        );
        assert_eq!(rig.mock.refresh_posts(), 1, "{case}");
    }
}

// Given: runs the harness would end, of which nothing was ever launched (no slot, no retirement
//        result, no launch record), a launch refused before any process was spawned, a launch
//        that failed after its child started and whose retirement nobody noted, and a launch
//        refused after `ready` that retired its own tree
// When: the driver ends them
// Then: only the last two kinds of evidence confirm: a launch that spawned nothing, and a
//       retirement that observed the tree gone; an empty table and an unknown run do not
#[tokio::test(flavor = "multi_thread")]
async fn a_run_is_confirmed_gone_only_by_a_retirement_or_by_a_launch_that_spawned_nothing() {
    use providers::provider::claude_agent_sdk::measure::driver::Driver as _;
    use std::os::unix::fs::PermissionsExt;
    // No slot and no result: not confirmed.
    let rig = LiveRig::new().await;
    let driver = rig.driver();
    assert_eq!(
        driver.release(&["run-ghost".to_owned()]).await,
        vec!["run-ghost".to_owned()],
        "an empty table is not a confirmation"
    );
    // Refused before any process: nothing to confirm.
    let rig = LiveRig::new().await;
    std::fs::set_permissions(&rig.profile.dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        rig.send("run-before", &first_turn("hello there"))
            .await
            .is_err()
    );
    assert_eq!(
        rig.driver().release(&["run-before".to_owned()]).await,
        Vec::<String>::new(),
        "no child was spawned"
    );
    // Failed before `ready`, with no record of a retirement: not confirmed.
    let stub = profile::private_dir();
    let _ = diag::stand_in_bundle(
        stub.path(),
        diag::Entry::NoisyAndGone("a stand-in that goes"),
        diag::Cli::PassThrough,
    );
    let rig = LiveRig::with(live_rig::RigSpec {
        bundle: Some(stub.path().to_owned()),
        ..Default::default()
    })
    .await;
    assert!(
        rig.send("run-after", &first_turn("hello there"))
            .await
            .is_err()
    );
    assert_eq!(
        rig.driver().release(&["run-after".to_owned()]).await,
        vec!["run-after".to_owned()],
        "a child was started and nothing observed its tree gone"
    );
    // Refused after `ready`: the launch retired its tree and noted it.
    let other = providers::provider::claude_agent_sdk::AccountId::of_uuids("somebody", "else");
    let rig = LiveRig::with(live_rig::RigSpec {
        expected: Some(other),
        ..Default::default()
    })
    .await;
    assert!(
        rig.send("run-refused", &first_turn("hello there"))
            .await
            .is_err()
    );
    assert_eq!(
        rig.driver().release(&["run-refused".to_owned()]).await,
        Vec::<String>::new(),
        "the refused launch's tree was observed gone"
    );
}

// ---- the host side of a launch, found before anything is reserved -----------------------

use providers::provider::claude_agent_sdk::{
    LaunchFailure, LocalProblem, install_host_services, local_preflight,
    measure::driver::Driver as _, take_launch_failure,
};

/// Moves the rig's session directory under a path so long that no relay socket fits below it (a
/// unix socket path is limited to 107 bytes), as a long `TMPDIR` does.
fn deepen_session_directory(rig: &LiveRig) {
    let deep = rig.base.parent().unwrap().join("d".repeat(90));
    std::fs::create_dir_all(&deep).unwrap();
    install_host_services(rig.ledger.clone(), &deep).unwrap();
}

// Given: the rig's own session directory, a bundle that does not exist, and the same rig with a
//        session directory too deep for a relay socket
// Then: the local check passes for the rig as it is, and names the first thing that is wrong in
//       the others, in a closed word, and sends nothing
#[tokio::test(flavor = "multi_thread")]
async fn the_local_check_names_what_a_launch_cannot_have() {
    let rig = LiveRig::new().await;
    local_preflight(&rig.settings)
        .await
        .expect("a host that can launch passes (the positive control)");
    let mut no_bundle = rig.settings.clone();
    no_bundle.bundle_dir = rig.base.join("no-such-bundle");
    assert_eq!(local_preflight(&no_bundle).await, Err(LocalProblem::Bundle));
    deepen_session_directory(&rig);
    assert_eq!(
        local_preflight(&rig.settings).await,
        Err(LocalProblem::RelaySocket)
    );
    assert_eq!(rig.mock.requests().len(), 0, "the check sent nothing");
}

// Given: a session directory too deep for a relay socket (the failure of the first measurement:
//        190 ms, no process, and a failure whose kind the sheet did not keep)
// When: the first call is sent without the local check
// Then: it fails in the launch before any process of it existed, and the call's own record says
//       so in closed words; nothing reached the service and no process was left
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_over_the_socket_path_limit_is_seen_as_not_sent() {
    let rig = LiveRig::new().await;
    deepen_session_directory(&rig);
    let driver = rig.driver_unchecked();
    let request = driver.request("run-deep", &first_turn("hello there"));
    let output = driver.send(&request).await;
    assert!(output.result.is_err());
    let note = output.launch_failure.expect("the launch noted its failure");
    assert_eq!(note.failure, LaunchFailure::Spawn);
    assert!(!note.spawn_attempted, "the spawn was never tried");
    assert_eq!(rig.mock.requests().len(), 0);
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
    assert_eq!(take_launch_failure("run-deep"), None, "read once");
    assert_eq!(
        driver.release(&["run-deep".to_owned()]).await,
        Vec::<String>::new(),
        "nothing was spawned, so nothing is unconfirmed"
    );
}

// Given: the same too-deep session directory, through the whole harness
// When: it runs with the local check, and then without it
// Then: with it nothing is reserved or sent and the sheet says `relay_socket`; without it the
//       first call is recorded `failed_not_sent` with the kind `spawn`, and no text of the error
#[tokio::test(flavor = "multi_thread")]
async fn the_harness_stops_on_a_deep_session_directory_with_or_without_the_local_check() {
    let rig = LiveRig::new().await;
    deepen_session_directory(&rig);
    let (report, sheets) = rehearse(&rig).await;
    assert_eq!(
        report.ending,
        Ending::Stopped(StopReason::LocalCheck("relay_socket"))
    );
    assert_eq!(report.sdk_left, 6, "nothing was reserved");
    assert_eq!(rig.mock.requests().len(), 0);
    let kinds = sheet_kinds(&sheets);
    assert_eq!(kinds, ["start", "preflight", "end"]);

    let start = Start {
        began_at: std::time::SystemTime::now(),
        question_id: "question-0123456789abcdef".into(),
        store: rig.profile.dir.clone(),
        expected_account: rig.account.as_str().to_owned(),
        sheet_dir: {
            let dir = tempfile::tempdir().unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            let path = dir.path().to_path_buf();
            std::mem::forget(dir);
            path
        },
        window: WINDOW,
        native: false,
        repeat: false,
        extra_usage_off_confirmed: true,
        quota_warning: Default::default(),
    };
    let sheet_dir = start.sheet_dir.clone();
    let driver = rig.driver_unchecked();
    let report = Harness::new(
        start.arm(&[]).unwrap(),
        &driver,
        None,
        Pace {
            gap: Duration::ZERO,
        },
    )
    .run()
    .await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::NotSent));
    assert_eq!(report.sdk_left, 5, "the attempt stays reserved");
    assert_eq!(rig.mock.requests().len(), 0);
    let raw = std::fs::read_to_string(sheet_dir.join("question-0123456789abcdef.jsonl")).unwrap();
    let result: Value = raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|r| r["record"] == "result")
        .unwrap();
    assert_eq!(result["outcome"], "failed_not_sent");
    assert_eq!(result["failure_class"], "request");
    assert_eq!(result["launch_failure"], "spawn");
    assert!(
        !raw.contains("SUN_LEN") && !raw.contains("cannot start"),
        "no text of the error in the sheet"
    );
    let _ = std::fs::remove_dir_all(&sheet_dir);
}

// Given: a launch refused after its child started (another account than the run is bound to)
// Then: the call's record says the launch failed in `credential_check`, with a process: it is not
//       "not sent", whatever is known of the child afterwards
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_refused_after_its_spawn_is_not_called_not_sent() {
    let other = providers::provider::claude_agent_sdk::AccountId::of_uuids("somebody", "else");
    let rig = LiveRig::with(live_rig::RigSpec {
        expected: Some(other),
        ..Default::default()
    })
    .await;
    let driver = rig.driver_unchecked();
    let request = driver.request("run-late", &first_turn("hello there"));
    let output = driver.send(&request).await;
    assert!(output.result.is_err());
    let note = output.launch_failure.expect("the launch noted its failure");
    assert_eq!(note.failure, LaunchFailure::CredentialCheck);
    assert!(note.spawn_attempted);
    assert_eq!(rig.mock.requests().len(), 0, "nothing was handed over");
}

fn sheet_kinds(sheets: &tempfile::TempDir) -> Vec<String> {
    std::fs::read_to_string(sheets.path().join("question-0123456789abcdef.jsonl"))
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["record"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

// Given: a launch whose spawn was tried and returned an error, which does not prove that no
//        process exists (the stand-in for a child whose exec was confirmed and whose monitoring
//        then failed to start), through the whole harness
// Then: the sheet records the call `unknown` with the kind `spawn`, never `failed_not_sent`, and
//       the attempt stays reserved
#[tokio::test(flavor = "multi_thread")]
async fn a_spawn_that_was_tried_and_failed_is_unknown_in_the_sheet() {
    let rig = LiveRig::new().await;
    providers::provider::claude_agent_sdk::fail_the_spawn_for_tests(true);
    let driver = rig.driver_unchecked();
    let request = driver.request("run-spawn", &first_turn("hello there"));
    let output = driver.send(&request).await;
    let note = output.launch_failure.expect("the launch noted its failure");
    assert_eq!(note.failure, LaunchFailure::Spawn);
    assert!(note.spawn_attempted, "the spawn was tried before it failed");

    let sheets = tempfile::tempdir().unwrap();
    std::fs::set_permissions(sheets.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let start = Start {
        began_at: std::time::SystemTime::now(),
        question_id: "question-0123456789abcdef".into(),
        store: rig.profile.dir.clone(),
        expected_account: rig.account.as_str().to_owned(),
        sheet_dir: sheets.path().to_path_buf(),
        window: WINDOW,
        native: false,
        repeat: false,
        extra_usage_off_confirmed: true,
        quota_warning: Default::default(),
    };
    let report = Harness::new(
        start.arm(&[]).unwrap(),
        &driver,
        None,
        Pace {
            gap: Duration::ZERO,
        },
    )
    .run()
    .await;
    assert_eq!(report.ending, Ending::Stopped(StopReason::Failed(None)));
    assert_eq!(report.sdk_left, 5);
    assert_eq!(rig.mock.requests().len(), 0);
    let result: Value =
        std::fs::read_to_string(sheets.path().join("question-0123456789abcdef.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|r| r["record"] == "result")
            .unwrap();
    assert_eq!(result["outcome"], "unknown");
    assert_eq!(result["launch_failure"], "spawn");
}

const START_FILE_ENV: &str = "EVORCH_TEST_START_FILE_TO_READ";

/// Runs, in a process of its own, the start file reading the program does. It does nothing in an
/// ordinary run; the test below starts this binary again on it.
#[test]
fn reads_the_start_file_named_by_the_environment_the_way_the_program_does() {
    if let Ok(path) = std::env::var(START_FILE_ENV) {
        providers::provider::claude_agent_sdk::measure::startfile::read_or_refuse(&path);
        std::process::exit(0);
    }
}

// Given: two start files that carry a made-up marker: one with a `quota_warning` that is no word of
//        the choice, one with a field the file does not have
// When: the program's own reading of a start file (`read_or_refuse`, which the example calls) is
//       run in a process of its own on each
// Then: it exits with code 2 before anything starts, and its whole stderr is the one line with the
//       fixed refusal; the marker is nowhere in it (the parse error quotes the text it refused)
#[test]
fn a_start_file_that_does_not_parse_is_refused_with_a_fixed_line_and_none_of_its_text() {
    use providers::provider::claude_agent_sdk::measure::startfile::PARSE_REFUSAL;

    let base = r#""question_id":"question-0123456789abcdef","store":"/s/auth",
        "expected_account":"acct-0123456789abcdef0123456789abcdef","bundle":"/b",
        "sheet_dir":"/sheets","window_secs":1200,"window_began_unix_secs":1796747632,
        "extra_usage_off_confirmed":true"#;
    let dir = tempfile::tempdir().unwrap();
    for (case, extra) in [
        (
            "a value that is no word",
            r#","quota_warning":"MARKER-0f3a9c""#,
        ),
        ("an unknown field", r#","MARKER-0f3a9c":true"#),
    ] {
        let path = dir.path().join("start.json");
        std::fs::write(&path, format!("{{{base}{extra}}}")).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "reads_the_start_file_named_by_the_environment_the_way_the_program_does",
                "--nocapture",
            ])
            .env(START_FILE_ENV, &path)
            .output()
            .unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert_eq!(out.status.code(), Some(2), "{case}: {stderr}");
        assert_eq!(
            stderr,
            format!("sdk_stage2_measure: the start file cannot be read: {PARSE_REFUSAL}\n"),
            "{case}"
        );
        assert!(
            !stderr.contains("MARKER") && !stdout.contains("MARKER"),
            "{case}"
        );
    }
}

// Given: a service that reports the paid overflow as in use for the run's account, through the
//        product's own live client
// When: the run's turn is served, and the run then asks for another
// Then: the first turn ends with the stop (the closed word and what the person does, not the
//       service's text), the second asks nothing of the service (one arrival in all), and a
//       run of a service that reports nothing of the kind completes its turn
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_of_paid_overflow_stops_the_run_and_sends_nothing_more() {
    let rig = LiveRig::new().await;
    rig.mock.answer_with_headers(&[
        "anthropic-ratelimit-unified-status: allowed",
        "anthropic-ratelimit-unified-overage-status: allowed",
        "anthropic-ratelimit-unified-overage-in-use: true",
    ]);
    let first = rig.send("run-billing", &first_turn("hello there")).await;
    let stopped = first.expect_err("the sign ends the step").to_string();
    assert!(
        stopped.contains("Extra Usage") && !stopped.contains("native"),
        "{stopped}"
    );
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 1);
    let second = rig.send("run-billing", &first_turn("and again")).await;
    assert!(
        second
            .expect_err("a stopped run is refused")
            .to_string()
            .contains("Extra Usage"),
    );
    rig.settle().await;
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "nothing more reached the service"
    );

    let ordinary = LiveRig::new().await;
    ordinary.mock.answer_with_headers(&[
        "anthropic-ratelimit-unified-status: allowed_warning",
        "anthropic-ratelimit-unified-reset: 4102444800",
        "anthropic-ratelimit-unified-representative-claim: five_hour",
        "anthropic-ratelimit-unified-overage-status: rejected",
    ]);
    ordinary
        .send("run-ordinary", &first_turn("hello there"))
        .await
        .expect("a warning of the allowance and a rejected overflow alone are not a stop");
}

// Given: the messages of a request of a 5.x model (a `role: "system"` entry of the CLI, user
//        messages as a plain string, as one text block and as several, an assistant message, a
//        tool result whose content is a string) recorded with the options the runtime suites use
// When: the stand-in records them
// Then: the system entry is kept apart and unchanged, a user message of one plain string is the
//       one text block of the same bytes, and nothing else is rewritten (the other attributes of
//       a message, a list of blocks, an assistant string, a tool result)
#[test]
fn the_recording_options_of_the_runtime_suites_rewrite_only_the_two_forms() {
    let messages = serde_json::json!([
        {"role": "user", "content": "first"},
        {"role": "system", "output_config": {"effort": "medium"}, "content": "# Environment"},
        {"role": "assistant", "content": "an assistant string"},
        {"role": "user", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]},
        {"role": "user", "name": "n", "content": "with an attribute"},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t", "content": "a result string"}]},
        {"role": "user", "content": [{"type": "text", "text": "one block", "cache_control": {"type": "ephemeral"}}]},
    ]);
    let mut recorded = mock::Recorded {
        tools: Vec::new(),
        model: String::new(),
        message_count: messages.as_array().unwrap().len(),
        tool_results: Vec::new(),
        last_is_tool_result: false,
        last_user_text: String::new(),
        body: serde_json::json!({"model": "m", "messages": messages.clone()}),
        prompt_bytes: 0,
        cached_bytes: 0,
        cli_system_entries: Vec::new(),
    };
    recorded.separate_cli_system_entries();
    recorded.user_strings_as_text_blocks();
    let kept = |index: usize| messages[index].clone();
    assert_eq!(recorded.cli_system_entries, [kept(1)]);
    assert_eq!(recorded.message_count, 6);
    assert_eq!(recorded.body["model"], "m");
    assert_eq!(
        recorded.body["messages"],
        serde_json::json!([
            {"role": "user", "content": [{"type": "text", "text": "first"}]},
            kept(2),
            kept(3),
            {"role": "user", "name": "n", "content": [{"type": "text", "text": "with an attribute"}]},
            kept(5),
            kept(6),
        ])
    );
}
