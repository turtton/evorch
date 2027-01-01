//! A lead's replies about GitHub candidates through its own `send`, and what the intake then
//! takes, against the runtime's lane-delivery fixture. Nothing here sleeps or reaches GitHub.
use super::github_candidates::{LEAD_THREAD, Lab, REPO, intake_thread};
use super::*;
use crate::compaction::sdk_result_correspondence::{BOTH_ROUTES, ReplyRoutes, call_values_routed};
use crate::github_delivery::{
    GITHUB_INBOX_HEADER, GITHUB_NOTICE_HEADER, GithubDeliveryOutcome, GithubHold, GithubNack,
};
use crate::github_intake::tests::{Authority, THREAD as INTAKE_THREAD};
use crate::github_replies::parse_reply;
use providers::ToolResultContent;
use serde_json::{Value, json};
use storage::github_candidate::{GithubReply, GithubReplyRecord, GithubReplyRecorded};
use storage::github_notice::{GithubItemKind, GithubNoticeInput, RoundCommit};

const SHAPE: &str = "A reply to a GitHub candidate takes exactly run_id, kind=\"reply\", reply_to and a non-empty message";
const TOO_LONG: &str = "instruction too long (max 1000 characters)";
const UNAVAILABLE: &str = "This candidate cannot be answered from this conversation";

/// A lead that took a candidate a live intake proposed.
struct Replying {
    lab: Lab,
    intake: RunId,
    candidate: String,
    calls: usize,
}

impl Replying {
    async fn new() -> Self {
        Self::over(Lab::new().await).await
    }

    async fn over(mut lab: Lab) -> Self {
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let intake = lab.intake(authority).await;
        let mut proposal = lab.proposal("a", 1);
        proposal.intake_run_id = intake.to_string();
        let candidate = lab.propose_as(proposal);
        lab.deliver("a").await;
        lab.sink.intake_views.store(true, Ordering::SeqCst);
        Self {
            lab,
            intake,
            candidate,
            calls: 0,
        }
    }

    fn reply(&self, message: &str) -> Value {
        json!({
            "run_id": self.intake.to_string(),
            "kind": "reply",
            "reply_to": self.candidate,
            "message": message,
        })
    }

    async fn call(&mut self, tool: &str, args: Value) -> (bool, String) {
        self.calls += 1;
        call_by_lead(&mut self.lab.f, self.lab.lead, tool, self.calls, args).await
    }

    async fn send(&mut self, args: Value) -> (bool, String) {
        self.call("send", args).await
    }

    /// Records a reply without scheduling a delivery of it.
    fn record(&self, reply: GithubReply) {
        let recorded = self
            .lab
            .handle()
            .record_github_reply(GithubReplyRecord {
                candidate_id: self.candidate.clone(),
                lead_thread: LEAD_THREAD.into(),
                lead_run_id: self.lab.lead.to_string(),
                intake_run_id: self.intake.to_string(),
                reply,
                expect: self.lab.expect("a"),
                now_ns: 100,
            })
            .unwrap();
        assert_eq!(recorded, GithubReplyRecorded::Recorded);
    }

    async fn drive_intake(&self) -> GithubDeliveryOutcome {
        self.lab
            .f
            .runtime
            .drive_github_delivery(INTAKE_THREAD)
            .await
            .unwrap()
    }

    fn items(&self, state: &str) -> i64 {
        self.lab.count(&format!(
            "SELECT COUNT(*) FROM github_intake_inbox WHERE state = '{state}'"
        ))
    }

    fn items_total(&self) -> i64 {
        self.lab.count("SELECT COUNT(*) FROM github_intake_inbox")
    }
}

/// The next scheduled delivery that found something to do or to hold; a conversation with
/// nothing pending ends `Empty`.
async fn next_outcome(
    ended: &mut tokio::sync::mpsc::UnboundedReceiver<GithubDeliveryOutcome>,
) -> GithubDeliveryOutcome {
    loop {
        match ended.recv().await.unwrap() {
            GithubDeliveryOutcome::Empty => {}
            outcome => return outcome,
        }
    }
}

/// `run`'s saved history.
fn history(f: &Fixture, run: RunId) -> Vec<Message> {
    let bundle = f
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_bundle(run)
        .unwrap()
        .unwrap();
    serde_json::from_str(&bundle.record.messages_json).unwrap()
}

fn texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The JSON lines of the inbox messages in `run`'s history.
fn inbox_lines(f: &Fixture, run: RunId) -> Vec<Value> {
    texts(&history(f, run))
        .iter()
        .filter_map(|text| text.strip_prefix(GITHUB_INBOX_HEADER))
        .flat_map(|body| body.lines())
        .map(|line| {
            assert!(!line.contains(['<', '>']), "{line}");
            serde_json::from_str(line).unwrap()
        })
        .collect()
}

/// Makes the waiting `lead` call `tool` once and returns that call's result.
async fn call_by_lead(
    f: &mut Fixture,
    lead: RunId,
    tool: &str,
    ordinal: usize,
    input: Value,
) -> (bool, String) {
    let id = format!("call-reply-{ordinal}");
    let (release, held) = tokio::sync::oneshot::channel();
    *f.model.hold_next.lock().unwrap() = Some(held);
    f.model.next_tools.lock().unwrap().insert(
        lead.to_string(),
        ContentBlock::ToolUse {
            id: id.clone(),
            name: tool.into(),
            input,
        },
    );
    f.runtime.send_message(lead, "answer".into()).unwrap();
    f.model.blocked.notified().await;
    release.send(()).unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    let requests = f.model.requests.lock().unwrap().clone();
    requests
        .iter()
        .rev()
        .flat_map(|request| request.iter().flat_map(|message| &message.content))
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if *tool_call_id == id => {
                let text = content
                    .iter()
                    .find_map(|part| match part {
                        ToolResultContent::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .unwrap();
                Some((*is_error, text))
            }
            _ => None,
        })
        .expect("the call's result")
}

// Given: a live intake and a lead that took its candidate
// When: the lead replies `accepted`
// Then: it is answered `recorded` and the intake takes one line, which is not a mailbox message
#[tokio::test]
async fn gcand_state_word_answers_recorded_schedules_intake() {
    let mut r = Replying::new().await;
    let before = history(&r.lab.f, r.intake);
    let mut ended = r
        .lab
        .f
        .runtime
        .shared
        .lanes
        .delivery
        .github
        .watch_scheduled();
    let args = r.reply("accepted");

    assert_eq!(r.send(args).await, (false, "recorded".into()));

    assert_eq!(
        next_outcome(&mut ended).await,
        GithubDeliveryOutcome::Delivered {
            notices: 0,
            inbox: 1
        }
    );
    assert_eq!(
        inbox_lines(&r.lab.f, r.intake),
        [json!({"from": "lead", "candidate_id": r.candidate, "state": "accepted"})]
    );
    let after = history(&r.lab.f, r.intake);
    assert_eq!(
        texts(&after[before.len()..])
            .iter()
            .filter(|text| text.contains(&r.candidate))
            .count(),
        1
    );
    assert_eq!(r.items("delivered"), 1);
    // The history tools show it as outside activity of its own kind, never as the owner's.
    let store = r.lab.f.runtime.shared.run_store.get().unwrap();
    let saved = store.restore_bundle(r.intake).unwrap().unwrap().record;
    let kinds: Vec<_> = store
        .notice_messages(
            &r.intake.to_string(),
            &saved.messages_json,
            Some(&r.lab.f.runtime),
        )
        .unwrap()
        .into_values()
        .collect();
    assert_eq!(kinds, [crate::run_store::NoticeKind::GithubInbox]);
}

// Given: a live intake and a lead that took its candidate
// When: the lead replies with other text
// Then: it is answered `recorded_instruction` and the intake takes the instruction
#[tokio::test]
async fn gcand_text_answers_recorded_instruction() {
    let mut r = Replying::new().await;
    let mut ended = r
        .lab
        .f
        .runtime
        .shared
        .lanes
        .delivery
        .github
        .watch_scheduled();
    let args = r.reply("check the tests");

    assert_eq!(r.send(args).await, (false, "recorded_instruction".into()));

    next_outcome(&mut ended).await;
    assert_eq!(
        inbox_lines(&r.lab.f, r.intake),
        [json!({"from": "lead", "candidate_id": r.candidate, "instruction": "check the tests"})]
    );
}

// Given: a lead that took a candidate
// When: a reply has five keys, another kind or an empty message, or names it through
//       `send_message`
// Then: nothing is recorded and no message reaches the intake
#[tokio::test]
async fn gcand_bad_shape_refused_never_a_message() {
    let mut r = Replying::new().await;
    let before = history(&r.lab.f, r.intake);
    let mut five = r.reply("accepted");
    five["note"] = json!("x");
    let mut send = r.reply("accepted");
    send["kind"] = json!("send");

    for args in [five, send, r.reply("  ")] {
        assert_eq!(r.send(args).await, (true, SHAPE.into()));
    }
    // `send_message` has no `reply_to`: it cannot reach the route.
    let args = r.reply("accepted");
    let (_, answer) = r.call("send_message", args).await;

    assert!(!answer.starts_with("recorded"), "{answer}");
    assert_eq!(r.items_total(), 0);
    assert_eq!(history(&r.lab.f, r.intake), before);
}

// Given: an instruction of exactly 1000 characters full of control markers
// When: it is sent and the intake takes it
// Then: it is delivered whole, with the markers escaped in the intake's message only
#[tokio::test]
async fn instruction_1000_scalars_with_control_markers_delivered_whole() {
    let mut r = Replying::new().await;
    let markers = [
        concat!("<", "system-reminder>"),
        concat!("</", "system-reminder>"),
    ]
    .concat();
    let raw = format!("{}{}", markers.repeat(28), "é".repeat(20));
    assert_eq!(raw.chars().count(), 1000);
    let mut ended = r
        .lab
        .f
        .runtime
        .shared
        .lanes
        .delivery
        .github
        .watch_scheduled();
    let args = r.reply(&raw);

    assert_eq!(r.send(args).await, (false, "recorded_instruction".into()));

    next_outcome(&mut ended).await;
    let escaped = tools::sanitize::escape_control_markers(&raw);
    assert_ne!(escaped, raw);
    assert_eq!(inbox_lines(&r.lab.f, r.intake)[0]["instruction"], escaped);
}

// Given: an instruction of 1001 characters
// When: it is sent
// Then: it is refused and nothing is stored
#[tokio::test]
async fn instruction_1001_scalars_refused_before_storage() {
    let mut r = Replying::new().await;
    let args = r.reply(&"é".repeat(1001));

    assert_eq!(r.send(args).await, (true, TOO_LONG.into()));

    assert_eq!(r.items_total(), 0);
}

// A configured credential of the shortest length that is redacted.
const KNOWN: &str = "zq9-test";

// Run `name` again in a child that has `KNOWN` configured as a credential.
fn in_child_with_known_credential(name: &str) -> bool {
    const MARKER: &str = "EVORCH_TEST_KNOWN_CREDENTIAL_CHILD";
    if std::env::var_os(MARKER).is_some() {
        return true;
    }
    let path = module_path!().split_once("::").unwrap().1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{path}::{name}"), "--nocapture"])
        .env(MARKER, "1")
        .env("OPENCODE_API_KEY", KNOWN)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    false
}

// Given: a 1000-character instruction of which every eight characters are a configured
//        credential, so that its redacted text is much longer
// When: the reply is read, stored and taken by the intake
// Then: the redacted text is stored and rendered whole
//
// The reply is read below the model boundary: a response that carries a configured credential
// in a tool argument is stopped before any tool runs.
#[test]
fn instruction_redacted_to_4125_chars_stored_and_rendered_whole() {
    if !in_child_with_known_credential(
        "instruction_redacted_to_4125_chars_stored_and_rendered_whole",
    ) {
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let r = Replying::new().await;
            let raw = KNOWN.repeat(125);
            assert_eq!(raw.chars().count(), 1000);
            let (_, reply) = parse_reply(&r.reply(&raw)).unwrap();
            let GithubReply::Instruction(stored) = reply.clone() else {
                panic!("an instruction: {reply:?}")
            };
            assert_eq!(stored.chars().count(), 4125);
            assert!(!stored.contains(KNOWN));

            r.record(reply);
            assert_eq!(
                r.drive_intake().await,
                GithubDeliveryOutcome::Delivered {
                    notices: 0,
                    inbox: 1
                }
            );

            assert_eq!(inbox_lines(&r.lab.f, r.intake)[0]["instruction"], stored);
        });
}

// Given: the saved argument of such a reply, which is redacted and longer than the limit
// When: its result is matched for a summary
// Then: `recorded_instruction` corresponds to it
#[test]
fn redacted_stored_instruction_argument_corresponds_to_recorded_instruction() {
    let redactor = secret_guard::SecretRedactor::with_known_values([KNOWN.to_owned()]);
    let saved = secret_guard::redact_text_to_fixed_point(&redactor, &KNOWN.repeat(125)).text;
    assert_eq!(saved.chars().count(), 4125);
    let args = json!({
        "run_id": "run-3",
        "kind": "reply",
        "reply_to": format!("gcand-{:032x}", 1),
        "message": saved,
    });
    let answer = [ToolResultContent::Text {
        text: "recorded_instruction".into(),
    }];

    let values = call_values_routed("send", &args, false, &answer, BOTH_ROUTES);

    assert!(values.unwrap().is_some());
}

// Given: replies into the GitHub candidate name space with each answer
// When: their results are matched with the route on and off
// Then: only the host's own pairs correspond, and other `send` calls are judged as before
#[test]
fn gcand_correspondence_matrix() {
    let id = format!("gcand-{:032x}", 1);
    let args = |kind: &str, message: &str| json!({"run_id": "run-3", "kind": kind, "reply_to": id, "message": message});
    let judge = |input: &Value, answer: &str, routes: ReplyRoutes| {
        let answer = [ToolResultContent::Text {
            text: answer.into(),
        }];
        call_values_routed("send", input, false, &answer, routes).is_ok()
    };
    let word = args("reply", "declined");
    let text = args("reply", "check the tests");
    let mut extra = word.clone();
    extra["note"] = json!("x");
    for (input, answer, corresponds) in [
        (&word, "recorded", true),
        (&word, "recorded_instruction", false),
        (&text, "recorded_instruction", true),
        (&text, "recorded", false),
        (&text, "msg-3", false),
        (&extra, "recorded", false),
        (&args("send", "declined"), "recorded", false),
        (&args("reply", " "), "recorded_instruction", false),
    ] {
        assert_eq!(
            judge(input, answer, BOTH_ROUTES),
            corresponds,
            "{input} {answer}"
        );
    }
    let off = ReplyRoutes {
        github: false,
        ..BOTH_ROUTES
    };
    assert!(judge(&word, "msg-3", off));
    assert!(!judge(&word, "recorded", off));
    let ordinary =
        json!({"run_id": "run-3", "kind": "reply", "reply_to": "msg-1", "message": "accepted"});
    assert!(!judge(&ordinary, "recorded", BOTH_ROUTES));
    assert!(judge(&ordinary, "msg-4", BOTH_ROUTES));
}

// Given: a lead that took a candidate
// When: its binding has no current view, or another conversation leads it now
// Then: the reply is unavailable and nothing is recorded
#[tokio::test]
async fn gcand_with_binding_off_or_other_lead_unavailable() {
    let mut r = Replying::new().await;
    let view = r.lab.sink.view_of("a");

    r.lab.sink.set_view("a", None);
    let args = r.reply("accepted");
    assert_eq!(r.send(args).await, (true, UNAVAILABLE.into()));
    let mut other = view.clone().unwrap();
    other.lead_thread = Some("another-conversation".into());
    r.lab.sink.set_view("a", Some(other));
    let args = r.reply("accepted");
    assert_eq!(r.send(args).await, (true, UNAVAILABLE.into()));

    assert_eq!(r.items_total(), 0);
}

// Given: a core that declared no GitHub delivery
// When: a run sends a reply into the candidate name space
// Then: the ordinary `send` answers it
#[tokio::test]
async fn gcand_without_github_route_is_ordinary_send() {
    let mut f = Fixture::new();
    let lead = f
        .runtime
        .delegate_chat(
            LEAD_THREAD,
            Role::Orchestrator,
            "coordinate".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    let args = json!({
        "run_id": "run-4242",
        "kind": "reply",
        "reply_to": format!("gcand-{:032x}", 1),
        "message": "accepted",
    });

    let (is_error, answer) = call_by_lead(&mut f, lead, "send", 1, args).await;

    assert!(is_error, "{answer}");
    assert!(![SHAPE, UNAVAILABLE].contains(&answer.as_str()), "{answer}");
}

// Given: a stopped intake
// When: the lead replies twice, and the owner then resumes the intake conversation
// Then: nothing is delivered or woken while it is stopped, and the resumed intake takes both
#[tokio::test]
async fn replies_wait_while_intake_stopped_delivered_after_explicit_resume() {
    // The saved intake is restored only with the catalog it started with.
    let lab = Lab::over(Fixture::with_executor(
        crate::github_intake::tests::stub_executor,
    ))
    .await;
    let mut r = Replying::over(lab).await;
    r.lab
        .f
        .runtime
        .stop(r.intake, crate::StopScope::SelfOnly)
        .unwrap();
    r.lab.f.phase(r.intake, AgentRunPhase::Stopped).await;
    let mut ended = r
        .lab
        .f
        .runtime
        .shared
        .lanes
        .delivery
        .github
        .watch_scheduled();
    for message in ["accepted", "look at the tests too"] {
        let args = r.reply(message);
        assert!(!r.send(args).await.0);
        // The delivery the reply scheduled ends before another is driven.
        assert_eq!(
            next_outcome(&mut ended).await,
            GithubDeliveryOutcome::Held(GithubHold::NoLiveIntake)
        );
    }

    assert_eq!(
        r.drive_intake().await,
        GithubDeliveryOutcome::Held(GithubHold::NoLiveIntake)
    );
    assert_eq!(r.items("pending"), 2);
    assert_eq!(r.lab.count("SELECT COUNT(*) FROM github_wake_slots"), 0);

    r.lab
        .f
        .runtime
        .resume_chat(r.intake, r.lab.intake_config())
        .unwrap();
    r.lab.f.phase(r.intake, AgentRunPhase::Waiting).await;
    // The owner's resume schedules the delivery itself.
    assert_eq!(
        next_outcome(&mut ended).await,
        GithubDeliveryOutcome::Delivered {
            notices: 0,
            inbox: 2
        }
    );
    assert_eq!(inbox_lines(&r.lab.f, r.intake).len(), 2);
}

// Given: a pending notice and a reply
// When: the intake takes them
// Then: the notice message and then the inbox message are appended and nothing before changes
#[tokio::test]
async fn notice_then_inbox_are_two_tail_appends_byte_for_byte() {
    let r = Replying::new().await;
    r.lab
        .handle()
        .github_commit_round(RoundCommit {
            expect: r.lab.expect("a"),
            intake_thread: intake_thread("a"),
            scans: Vec::new(),
            notices: vec![GithubNoticeInput {
                repo: REPO.into(),
                kind: GithubItemKind::Issue,
                number: 7,
                created_at: None,
                author_login: Some("alice".into()),
            }],
            rotation: 1,
            now_ns: 100,
        })
        .unwrap();
    r.record(GithubReply::Instruction("check the tests".into()));
    let before = history(&r.lab.f, r.intake);

    assert_eq!(
        r.drive_intake().await,
        GithubDeliveryOutcome::Delivered {
            notices: 1,
            inbox: 1
        }
    );

    let after = history(&r.lab.f, r.intake);
    let wire = |messages: &[Message]| {
        messages
            .iter()
            .map(|message| serde_json::to_string(message).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(wire(&after[..before.len()]), wire(&before));
    let appended = texts(&after[before.len()..]);
    assert!(
        appended[0].starts_with(GITHUB_NOTICE_HEADER),
        "{appended:?}"
    );
    assert_eq!(
        appended[1],
        format!(
            "{GITHUB_INBOX_HEADER}{{\"from\":\"lead\",\"candidate_id\":\"{}\",\"instruction\":\"check the tests\"}}\n",
            r.candidate
        )
    );
}

// Given: a claimed reply
// When: the settings change before the intake adopts it, and the new settings ignore the
//       item's author
// Then: the adoption is nacked, and no later claim delivers it, whatever the settings say then
#[tokio::test]
async fn policy_change_during_claim_nack_then_cold_start_never_delivers() {
    let r = Replying::new().await;
    r.record(GithubReply::Instruction("check the tests".into()));
    let adoption = r.lab.sink.intake_calls.load(Ordering::SeqCst) + 2;
    r.lab.sink.intake_hooks.lock().unwrap().insert(
        adoption,
        Box::new(|view| view.as_mut().unwrap().expect.config_revision += 1),
    );

    assert_eq!(
        r.drive_intake().await,
        GithubDeliveryOutcome::Nacked(GithubNack::Stale)
    );
    assert_eq!(r.items("pending"), 1);

    let mut view = r.lab.sink.view_of("a").unwrap();
    view.ignore = vec!["alice".into()];
    r.lab.sink.set_view("a", Some(view.clone()));
    assert_ne!(
        r.drive_intake().await,
        GithubDeliveryOutcome::Delivered {
            notices: 0,
            inbox: 1
        }
    );
    view.ignore.clear();
    r.lab.sink.set_view("a", Some(view));
    assert_eq!(r.drive_intake().await, GithubDeliveryOutcome::Empty);

    assert_eq!(r.items("obsolete"), 1);
    assert!(inbox_lines(&r.lab.f, r.intake).is_empty());
}
