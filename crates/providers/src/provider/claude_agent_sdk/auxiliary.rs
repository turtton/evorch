//! Disposable SDK sessions for the requests that are not a run's own inference (ADR 0048,
//! "Auxiliary requests"): a title, a routing question and an escalation review.
//!
//! Each request starts a session of its own, under a new session ID and a scratch directory of
//! its own, with no built-in tool and no MCP server, gets one answer and is retired. It never
//! touches a run's resident session, directory, binding or transcript copy.
//!
//! One owner task holds everything a request creates, from the moment the request is made to
//! the moment its process tree is confirmed gone: the slot, the scratch directory and the
//! session. The caller only waits for the owner's answer. A caller that goes away, a run that
//! ends and a deadline all reach the owner the same way, through one cancel flag:
//!
//! - before the process guard commits the spawn, the flag vetoes it, so no child exists;
//! - after it, the owner kills the tree and looks at it until it is gone, and only then
//!   removes the scratch directory and returns the slot. A tree that cannot be confirmed gone
//!   keeps its slot (and its scratch directory) until the core restarts.

use std::{sync::Arc, time::Duration};

use serde_json::Value;
use tokio::sync::{oneshot, watch};

use super::{
    billing,
    client::{
        Generation, LaunchTarget, SdkSettings, bridge_error, create_session_dir, launch_target,
        open_pinned_bundle, unavailable,
    },
    convert, hub,
    protocol::{BridgeFrame, ToolContent},
    resident::{self, ResidentPermit},
    session::{AuxiliaryLaunch, BridgeConfig, BridgeError, BridgeSession, LinuxProc, RetireError},
    signals,
};
use crate::{ChatResponse, ContentBlock, FinishReason, Message, ProviderError, Role};

/// How long a request may take in all: waiting for a slot, starting and answering. The wait for a
/// slot is the part that grows when other requests (or trees that cannot be confirmed stopped)
/// hold them.
const DEADLINE: Duration = Duration::from_secs(120);

/// The tool the CLI synthesizes for a session that has an output schema.
const STRUCTURED_OUTPUT_TOOL: &str = "StructuredOutput";

#[cfg(feature = "live-test-endpoints")]
static DEADLINE_FOR_TESTS: std::sync::Mutex<Option<Duration>> = std::sync::Mutex::new(None);

/// Replaces the deadline of every auxiliary request of this process (`None` restores it). Tests
/// only: no product build carries the feature.
#[cfg(feature = "live-test-endpoints")]
pub fn set_auxiliary_deadline_for_tests(deadline: Option<Duration>) {
    *DEADLINE_FOR_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = deadline;
}

#[cfg(feature = "live-test-endpoints")]
fn deadline() -> Duration {
    DEADLINE_FOR_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .unwrap_or(DEADLINE)
}

#[cfg(not(feature = "live-test-endpoints"))]
const fn deadline() -> Duration {
    DEADLINE
}

/// One auxiliary request.
pub(super) struct Request {
    /// The run that owns the request: the run under review, or the synthetic run of a title or a
    /// routing question.
    pub owner: String,
    /// Whether the owner is a run that is released and forgotten (a review): only then is the
    /// outcome of the retirement kept for whoever ends the run, and a billing stop remembered.
    pub run_owned: bool,
    pub model: String,
    pub system: String,
    pub user: String,
    /// The schema of the answer: the request is then an escalation review.
    pub schema: Option<Value>,
    pub generation: Generation,
}

/// Asks the model once on a session of its own.
///
/// # Errors
/// The request could not be served or answered, or the answer is not valid; the error says
/// which, and nothing is sent anywhere else.
pub(super) async fn ask(
    settings: &SdkSettings,
    request: Request,
) -> Result<ChatResponse, ProviderError> {
    if request.run_owned
        && let Some(stopped) = billing::refusal(&request.owner)
    {
        return Err(stopped);
    }
    let host = hub::host_services().ok_or_else(|| {
        unavailable("the core has not installed its process ledger and session directory")
    })?;
    let bundle = open_pinned_bundle(&settings.bundle_dir)
        .map_err(|error| unavailable(format!("the bundle is refused: {error}")))?;
    let target = launch_target(settings)?;

    let (withdraw, cancelled) = watch::channel(false);
    let withdraw = Arc::new(withdraw);
    let registration = hub::register_auxiliary(&request.owner, Arc::clone(&withdraw));
    let until = tokio::time::Instant::now() + deadline();
    let (answer, answered) = oneshot::channel();
    let owner = request.owner.clone();
    let task = tokio::spawn(async move {
        let _registration = registration;
        let outcome = serve(host, bundle, target, request, cancelled, until).await;
        let _ = answer.send(outcome);
    });
    hub::track_retiring(&owner, task);
    // The caller going away withdraws the request; the owner then ends it on its own.
    let _withdraw_on_drop = WithdrawOnDrop(withdraw);
    answered
        .await
        .unwrap_or_else(|_| Err(unavailable("the auxiliary request ended unexpectedly")))
}

struct WithdrawOnDrop(Arc<watch::Sender<bool>>);

impl Drop for WithdrawOnDrop {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

async fn withdrawn(cancelled: &mut watch::Receiver<bool>) {
    let _ = cancelled.wait_for(|withdrawn| *withdrawn).await;
}

fn withdrawn_error() -> ProviderError {
    unavailable("the auxiliary request was withdrawn (its run ended or its caller left)")
}

fn deadline_error() -> ProviderError {
    let (_, _, kept) = resident::auxiliary_trees();
    unavailable(format!(
        "the auxiliary request did not finish within {} s; {kept} of {} auxiliary slots are held by sessions that could not be confirmed stopped and stay held until the core restarts",
        deadline().as_secs(),
        resident::AUXILIARY_SLOTS
    ))
}

/// The owner: everything the request creates is held here until its tree is gone.
async fn serve(
    host: hub::HostServices,
    bundle: super::bundle::BridgeBundle,
    target: LaunchTarget,
    request: Request,
    mut cancelled: watch::Receiver<bool>,
    until: tokio::time::Instant,
) -> Result<ChatResponse, ProviderError> {
    let permit = tokio::select! {
        biased;
        () = withdrawn(&mut cancelled) => return Err(withdrawn_error()),
        () = tokio::time::sleep_until(until) => return Err(deadline_error()),
        permit = ResidentPermit::auxiliary() => permit,
    };
    // Withdrawn while the last slot was being taken: nothing is created.
    if *cancelled.borrow() {
        return Err(withdrawn_error());
    }
    let scratch = host.work_root.join(format!(
        "q{:011x}",
        uuid::Uuid::new_v4().as_u128() & 0x0fff_ffff_ffff
    ));
    create_session_dir(&host.work_root, &scratch).map_err(|error| {
        unavailable(format!("the session directory cannot be created: {error}"))
    })?;
    let work = hub::WorkDir(scratch.clone());

    let session_id = uuid::Uuid::new_v4().to_string();
    let ledger = host.ledger;
    let mut config = match target {
        LaunchTarget::Offline(upstream) => BridgeConfig::offline(
            bundle,
            scratch,
            request.model.clone(),
            request.system.clone(),
            Vec::new(),
            ledger,
            upstream,
        ),
        LaunchTarget::Live(profile) => BridgeConfig::live(
            bundle,
            scratch,
            request.model.clone(),
            request.system.clone(),
            Vec::new(),
            ledger,
            profile,
        ),
    };
    config.max_output_tokens = request.generation.max_output_tokens;
    config.effort = request.generation.effort.clone();
    config.session_id = session_id.clone();
    config.auxiliary = Some(AuxiliaryLaunch {
        output_schema: request.schema.clone(),
        cancel: cancelled.clone(),
        deadline: until,
    });
    // A handshake is not interrupted (it ends the launch's own way); it is kept inside what is
    // left of the deadline.
    let left = until.saturating_duration_since(tokio::time::Instant::now());
    config.startup_timeout = config.startup_timeout.min(left.max(Duration::from_secs(1)));

    let mut session = match BridgeSession::start_admitted(config, permit).await {
        Ok(session) => session,
        Err(BridgeError::Spawn(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::TimedOut
            ) =>
        {
            drop(work);
            return Err(if *cancelled.borrow() {
                withdrawn_error()
            } else {
                deadline_error()
            });
        }
        Err(error) => {
            drop(work);
            return Err(bridge_error(error));
        }
    };

    let outcome = tokio::select! {
        biased;
        () = withdrawn(&mut cancelled) => Err(withdrawn_error()),
        () = tokio::time::sleep_until(until) => Err(deadline_error()),
        answer = converse(&mut session, &request, &session_id) => answer,
    };

    let retired = match hub::retire_source_override(&request.owner) {
        Some(source) => {
            session
                .retire_with(&*source, hub::DROP_RETIRE_DEADLINE)
                .await
        }
        None => {
            session
                .retire_with(&LinuxProc, hub::DROP_RETIRE_DEADLINE)
                .await
        }
    };
    note_retirement(&request, &retired);
    match retired {
        Ok(_) => drop(work),
        Err(error) => {
            tracing::warn!(%error, "an auxiliary Claude Agent SDK session could not be confirmed stopped; its slot stays held");
            session.keep_counted();
            // Whatever may still run keeps its directory.
            std::mem::forget(work);
        }
    }
    outcome
}

fn note_retirement(request: &Request, retired: &Result<super::session::Retired, RetireError>) {
    if request.run_owned {
        hub::note_launch_retirement(
            &request.owner,
            retired.as_ref().map(|_| ()).map_err(ToString::to_string),
        );
    }
}

/// What the session may offer: nothing, or the CLI's own structured-output tool.
fn expected_tools(schema: Option<&Value>) -> Vec<&'static str> {
    if schema.is_some() {
        vec![STRUCTURED_OUTPUT_TOOL]
    } else {
        Vec::new()
    }
}

/// One turn and its single answer. Any frame that is not part of one inference, a tool call, a
/// second inference, an announced re-send (the CLI's own refresh-and-resend after a 401) or an
/// end without a valid answer is an error, and the session is killed by the caller.
async fn converse(
    session: &mut BridgeSession,
    request: &Request,
    session_id: &str,
) -> Result<ChatResponse, ProviderError> {
    session
        .send_turn_blocks(
            "auxiliary",
            &[ToolContent::Text {
                text: request.user.clone(),
            }],
        )
        .await
        .map_err(bridge_error)?;
    let expected = expected_tools(request.schema.as_ref());
    let mut completed: Option<(convert::Step, Vec<Value>)> = None;
    let mut window: Option<convert::WindowSeen> = None;
    let mut output_seen = false;
    loop {
        let frame = session.next_frame().await.map_err(bridge_error)?;
        signals::observe(&request.owner, &frame);
        if request.run_owned
            && let Some(signal) = signals::signal_of(&frame)
            && let Some(word) = billing::sign_of(&signal)
        {
            billing::halt(&request.owner, word);
            return Err(billing::error_for(word));
        }
        match frame {
            BridgeFrame::StreamEvent { .. } => output_seen = true,
            BridgeFrame::SessionInit {
                session_id: reported,
                tools,
                mcp_servers,
                ..
            } => {
                if reported != session_id {
                    return Err(unavailable(format!(
                        "the SDK runs session {reported}, the host started {session_id}"
                    )));
                }
                let mut offered: Vec<&str> = tools.iter().map(String::as_str).collect();
                offered.sort_unstable();
                if offered != expected || !mcp_servers.is_empty() {
                    return Err(unavailable(format!(
                        "an auxiliary session offers {offered:?} and {} MCP servers, expected {expected:?} and none",
                        mcp_servers.len()
                    )));
                }
            }
            BridgeFrame::Completed {
                content,
                stop_reason,
                usage,
                ..
            } => {
                if completed.is_some() {
                    return Err(unavailable(
                        "the SDK ran a second inference for an auxiliary request",
                    ));
                }
                output_seen = true;
                let kept: Vec<Value> = content
                    .iter()
                    .filter(|block| !is_structured_call(block, request.schema.is_some()))
                    .cloned()
                    .collect();
                let step = convert::step_from_completed(&kept, stop_reason.as_deref(), &usage)?;
                completed = Some((step, content));
            }
            BridgeFrame::ToolCall { name, .. } => {
                return Err(unavailable(format!(
                    "an auxiliary session called the tool {name}; it serves none"
                )));
            }
            BridgeFrame::ApiRetry { error_status, .. } => {
                // The CLI announced that it sends the request again (after a refused credential
                // it refreshes and resends): whatever the resend returns is not adopted.
                return Err(match error_status {
                    Some(status) => ProviderError::Http {
                        status: u16::try_from(status).unwrap_or(0),
                        body: "the CLI announced a resend of the request".to_owned(),
                    },
                    None => unavailable("the CLI announced a resend of the request"),
                });
            }
            BridgeFrame::RateLimit {
                status, resets_at, ..
            } => {
                window = Some(convert::WindowSeen {
                    rejected: status.as_deref() == Some("rejected"),
                    resets_at,
                });
            }
            BridgeFrame::TurnResult {
                is_error,
                api_error_status,
                error_text,
                structured_output,
                ..
            } => {
                if is_error {
                    return Err(convert::turn_error(
                        api_error_status,
                        error_text.as_deref(),
                        window,
                        std::time::SystemTime::now(),
                    ));
                }
                let Some((step, _)) = completed else {
                    return Err(unavailable("the turn ended without a response"));
                };
                return finish(
                    step,
                    request.schema.is_some(),
                    structured_output,
                    output_seen,
                );
            }
            BridgeFrame::Rejected { reason, .. } => {
                return Err(unavailable(format!(
                    "the bridge refused the turn: {reason}"
                )));
            }
            BridgeFrame::Fatal { code, message, .. } => {
                return Err(unavailable(format!(
                    "the bridge stopped ({code}): {message}"
                )));
            }
            BridgeFrame::InputConsumed { .. } | BridgeFrame::InputObserved { .. } => {}
            other @ (BridgeFrame::Hello { .. } | BridgeFrame::Ready { .. } | BridgeFrame::Bye) => {
                return Err(unavailable(format!("unexpected frame {other:?}")));
            }
        }
    }
}

fn is_structured_call(block: &Value, structured: bool) -> bool {
    structured
        && block["type"] == "tool_use"
        && block["name"].as_str() == Some(STRUCTURED_OUTPUT_TOOL)
}

/// The answer of a request that ended well. A review's answer is the object the CLI validated
/// against the schema; anything else (no object, a null) is not an answer.
fn finish(
    step: convert::Step,
    structured: bool,
    output: Option<Value>,
    output_seen: bool,
) -> Result<ChatResponse, ProviderError> {
    let mut response = step.response;
    if !structured {
        return if output_seen {
            Ok(response)
        } else {
            Err(unavailable("the turn ended without an answer"))
        };
    }
    let Some(output @ Value::Object(_)) = output else {
        return Err(unavailable(
            "the structured output of the review is missing or is not an object",
        ));
    };
    response.message = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: output.to_string(),
        }],
    };
    response.finish_reason = FinishReason::Stop;
    Ok(response)
}
