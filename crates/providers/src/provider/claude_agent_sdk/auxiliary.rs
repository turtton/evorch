//! Disposable SDK sessions for the requests that are not a run's own inference (ADR 0048,
//! "Auxiliary requests"): a title, a routing question, an escalation review, and an
//! evaluation's user simulation and judging.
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
    convert, efforts, fork, hub, limits,
    protocol::{BridgeFrame, CatalogTool, ModelUsageSeen, SearchHit, ToolContent},
    resident::{self, ResidentPermit},
    session::{AuxiliaryLaunch, BridgeConfig, BridgeError, BridgeSession, HostProc, RetireError},
    signals,
};
use crate::{ChatResponse, ContentBlock, FinishReason, Message, ProviderError, Role, Usage};

/// How long a request may take in all: waiting for a slot, starting and answering. The wait for a
/// slot is the part that grows when other requests (or trees that cannot be confirmed stopped)
/// hold them.
const DEADLINE: Duration = Duration::from_secs(120);

/// The tool the CLI synthesizes for a session that has an output schema.
const STRUCTURED_OUTPUT_TOOL: &str = "StructuredOutput";

/// The CLI's own web-search tool: the one built-in tool, in the one session that has it.
const WEB_SEARCH_TOOL: &str = "WebSearch";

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
    /// The schema of the answer (an escalation review, a user simulation or a judging).
    pub schema: Option<Value>,
    /// The request is a web search: the session offers the CLI's own `WebSearch` and the answer
    /// is what the model says after exactly one search, with the hits the CLI reported.
    pub search: bool,
    /// Keeps accounting available if the CLI reports usage but the auxiliary answer is refused.
    pub usage_sink: Option<Arc<dyn Fn(Usage) + Send + Sync>>,
    pub generation: Generation,
    /// The request is a side question: it is answered from a fork of the owner run's session.
    pub fork: Option<ForkStart>,
}

/// What a fork needs besides the question: the run's tool catalog (so that its tools are the
/// run's, none of which it answers) and the conversation the question is about, to be judged
/// against the run's last confirmed position.
pub(super) struct ForkStart {
    pub catalog: Vec<CatalogTool>,
    pub catalog_digest: String,
    /// Content digests of the conversation before the question, without the instructions.
    pub history: Vec<String>,
    pub settled: bool,
}

/// What an auxiliary request answered with.
pub(super) struct Answered {
    pub response: ChatResponse,
    /// The hits of the one search (empty for any other request).
    pub hits: Vec<SearchHit>,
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
    run(settings, request)
        .await
        .map(|answered| answered.response)
}

/// Searches the web once on a session of its own (ADR 0048 §4: the one built-in tool, in the one
/// session that has it).
///
/// # Errors
/// As [`ask`], and a search that did not run (or ran more than once) is an error.
pub(super) async fn search(
    settings: &SdkSettings,
    request: Request,
) -> Result<Answered, ProviderError> {
    run(settings, request).await
}

async fn run(settings: &SdkSettings, request: Request) -> Result<Answered, ProviderError> {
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
    let (registration, point) = match &request.fork {
        None => (
            hub::register_auxiliary(&request.owner, Arc::clone(&withdraw)).map_err(unavailable)?,
            None,
        ),
        Some(start) => {
            // The fork point is read and the fork registered with its owner in one step; what
            // the question is about is judged against it before anything is created.
            let (point, registration) =
                hub::begin_fork(&request.owner, Arc::clone(&withdraw)).map_err(unavailable)?;
            let expected = hub::ForkKey {
                profile: settings.profile.clone(),
                account: settings.account_id.clone(),
                versions: super::store::Versions::of(&bundle),
                model: request.model.clone(),
                system_digest: convert::digest(&[&request.system]),
                catalog_digest: start.catalog_digest.clone(),
                generation: request.generation.clone(),
            };
            fork::judge(&point, &expected, &start.history, start.settled).map_err(unavailable)?;
            (registration, Some((point, expected)))
        }
    };
    let until = tokio::time::Instant::now() + deadline();
    let (answer, answered) = oneshot::channel();
    let owner = request.owner.clone();
    let task = tokio::spawn(async move {
        let _registration = registration;
        let outcome = serve(host, bundle, target, request, point, cancelled, until).await;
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
    point: Option<(hub::ForkPoint, hub::ForkKey)>,
    mut cancelled: watch::Receiver<bool>,
    until: tokio::time::Instant,
) -> Result<Answered, ProviderError> {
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
    // The slot may have been waited for while the run moved on: what is copied is the run's
    // position now, judged again against the question, and nothing is created for another.
    let point = match (point, &request.fork) {
        (Some((_, expected)), Some(start)) => {
            let current = hub::fork_point_of(&request.owner).ok_or_else(|| {
                unavailable("the run no longer has a confirmed position to answer from")
            })?;
            fork::judge(&current, &expected, &start.history, start.settled).map_err(unavailable)?;
            Some(current)
        }
        _ => None,
    };
    let scratch = host.work_root.join(format!(
        "q{:011x}",
        uuid::Uuid::new_v4().as_u128() & 0x0fff_ffff_ffff
    ));
    create_session_dir(&host.work_root, &scratch).map_err(|error| {
        unavailable(format!("the session directory cannot be created: {error}"))
    })?;
    let work = hub::WorkDir(scratch.clone());
    let catalog = request
        .fork
        .as_ref()
        .map(|start| start.catalog.clone())
        .unwrap_or_default();
    if let Some(point) = &point {
        // The run's confirmed bytes, and nothing past them, into this fork's own directory.
        let (point, into) = (point.clone(), scratch.join("config"));
        let copied = tokio::task::spawn_blocking(move || fork::copy_into(&point, &into))
            .await
            .map_err(|error| {
                unavailable(format!("the copy of the run's session failed: {error}"))
            })?;
        if let Err(why) = copied {
            drop(work);
            return Err(unavailable(why));
        }
    }
    let session_id = uuid::Uuid::new_v4().to_string();
    let ledger = host.ledger;
    let mut config = match target {
        LaunchTarget::Offline(upstream) => BridgeConfig::offline(
            bundle,
            scratch,
            request.model.clone(),
            request.system.clone(),
            catalog,
            ledger,
            upstream,
        ),
        LaunchTarget::Live(profile) => BridgeConfig::live(
            bundle,
            scratch,
            request.model.clone(),
            request.system.clone(),
            catalog,
            ledger,
            profile,
        ),
    };
    config.max_output_tokens = request.generation.max_output_tokens;
    config.effort = request.generation.effort.clone();
    config.session_id = session_id.clone();
    config.auxiliary = Some(AuxiliaryLaunch {
        output_schema: request.schema.clone(),
        search: request.search,
        fork_of: point.as_ref().map(|point| point.session_id.clone()),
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

    // What the launched session reports for the model decides the effort before anything is
    // asked of it; a refusal retires the session like any other end.
    let outcome = match efforts::judge(
        &request.model,
        request.generation.effort.as_deref(),
        &session.ready().efforts,
        limits::REPORTED_NOT_CARRIED,
    ) {
        Err(refused) => Err(ProviderError::from(refused)),
        Ok(()) => tokio::select! {
            biased;
            () = withdrawn(&mut cancelled) => Err(withdrawn_error()),
            () = tokio::time::sleep_until(until) => Err(deadline_error()),
            answer = converse(&mut session, &request, &session_id) => answer,
        },
    };

    let retired = match hub::retire_source_override(&request.owner) {
        Some(source) => {
            session
                .retire_with(&*source, hub::DROP_RETIRE_DEADLINE)
                .await
        }
        None => {
            session
                .retire_with(&HostProc, hub::DROP_RETIRE_DEADLINE)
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

/// What the session may offer: nothing, the CLI's own structured-output tool, (a web search) the
/// CLI's own `WebSearch`, or (a fork) the run's own catalog.
fn expected_tools(request: &Request) -> Vec<String> {
    if let Some(fork) = &request.fork {
        let mut names: Vec<String> = fork
            .catalog
            .iter()
            .map(|tool| format!("{}{}", convert::TOOL_PREFIX, tool.name))
            .collect();
        names.sort_unstable();
        names
    } else if request.search {
        vec![WEB_SEARCH_TOOL.to_owned()]
    } else if request.schema.is_some() {
        vec![STRUCTURED_OUTPUT_TOOL.to_owned()]
    } else {
        Vec::new()
    }
}

/// What a search session has seen of its one search.
#[derive(Default)]
struct SearchProgress {
    /// The model asked for the search (the step before the answer).
    asked: bool,
    /// The hits the CLI reported for it.
    hits: Option<Vec<SearchHit>>,
    usage: SearchUsage,
}

/// Usage of every inference the session ran, the search's own included.
#[derive(Default)]
struct SearchUsage {
    totals: Option<Usage>,
    usage_sink: Option<Arc<dyn Fn(Usage) + Send + Sync>>,
    usage_reported: bool,
    finished: bool,
}

impl Drop for SearchUsage {
    fn drop(&mut self) {
        if !self.finished
            && self.usage_reported
            && let (Some(sink), Some(usage)) = (&self.usage_sink, self.totals)
        {
            sink(usage);
        }
    }
}

/// Whether a step asks for the CLI's `WebSearch`. Any other tool call is an error.
fn asks_for_search(content: &[Value]) -> Result<bool, ProviderError> {
    let mut asked = false;
    for block in content {
        if block["type"] == "tool_use" {
            if block["name"].as_str() != Some(WEB_SEARCH_TOOL) {
                return Err(unavailable(
                    "a search session called a tool other than WebSearch",
                ));
            }
            asked = true;
        }
    }
    Ok(asked)
}

/// The usage of all the models a turn called, as its result reports them.
fn usage_of_models(models: &[ModelUsageSeen]) -> Usage {
    let mut total = Usage::default();
    for model in models {
        let read = model.cache_read_input_tokens.unwrap_or(0);
        let write = model.cache_creation_input_tokens.unwrap_or(0);
        total.input_tokens = total
            .input_tokens
            .saturating_add(model.input_tokens.unwrap_or(0))
            .saturating_add(read)
            .saturating_add(write);
        total.output_tokens = total
            .output_tokens
            .saturating_add(model.output_tokens.unwrap_or(0));
        total.cache_read_tokens = total.cache_read_tokens.saturating_add(read);
        total.cache_write_tokens = total.cache_write_tokens.saturating_add(write);
    }
    total
}

/// One turn and its single answer. Any frame that is not part of one inference, a tool call, a
/// second inference, an announced re-send (the CLI's own refresh-and-resend after a 401) or an
/// end without a valid answer is an error, and the session is killed by the caller.
///
/// A search session is the one exception to "one inference": it asks for its one `WebSearch`
/// (a step the CLI answers itself, reporting the hits), and then gives its answer. A second
/// search, a tool other than `WebSearch`, an answer without a search and a search without hits
/// are errors.
async fn converse(
    session: &mut BridgeSession,
    request: &Request,
    session_id: &str,
) -> Result<Answered, ProviderError> {
    session
        .send_turn_blocks(
            "auxiliary",
            &[ToolContent::Text {
                text: request.user.clone(),
            }],
        )
        .await
        .map_err(bridge_error)?;
    let expected = expected_tools(request);
    let mut completed: Option<(convert::Step, Vec<Value>)> = None;
    let mut window: Option<convert::WindowSeen> = None;
    let mut output_seen = false;
    let mut search = SearchProgress {
        usage: SearchUsage {
            usage_sink: request.usage_sink.clone(),
            ..Default::default()
        },
        ..Default::default()
    };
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
                let mut offered: Vec<String> = tools.clone();
                offered.sort_unstable();
                let servers = usize::from(request.fork.is_some());
                if offered != expected || mcp_servers.len() != servers {
                    return Err(unavailable(format!(
                        "an auxiliary session offers {offered:?} and {} MCP servers, expected {expected:?} and {servers}",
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
                if request.fork.is_some() && content.iter().any(|block| block["type"] == "tool_use")
                {
                    #[cfg(feature = "live-test-endpoints")]
                    super::wait_at_fork_tool_request_for_tests().await;
                    // A fork that was asked for a tool is not answered: the owner kills the tree, and the
                    // caller gets the call as the answer, which it refuses.
                    return Ok(Answered {
                        response: tool_request(&content, &usage),
                        hits: Vec::new(),
                    });
                }
                if request.search {
                    let (step_usage, reported) = convert::usage_of(&usage);
                    if reported {
                        let sum = search.usage.totals.get_or_insert_with(Usage::default);
                        sum.input_tokens = sum.input_tokens.saturating_add(step_usage.input_tokens);
                        sum.output_tokens =
                            sum.output_tokens.saturating_add(step_usage.output_tokens);
                        sum.cache_read_tokens = sum
                            .cache_read_tokens
                            .saturating_add(step_usage.cache_read_tokens);
                        sum.cache_write_tokens = sum
                            .cache_write_tokens
                            .saturating_add(step_usage.cache_write_tokens);
                        search.usage.usage_reported = true;
                    }
                    if asks_for_search(&content)? {
                        if search.asked {
                            return Err(unavailable("a search session asked for a second search"));
                        }
                        search.asked = true;
                        continue;
                    }
                    if !search.asked {
                        return Err(unavailable(
                            "a search session answered without having searched",
                        ));
                    }
                }
                let kept: Vec<Value> = content
                    .iter()
                    .filter(|block| !is_structured_call(block, request.schema.is_some()))
                    .cloned()
                    .collect();
                let step = convert::step_from_completed(&kept, stop_reason.as_deref(), &usage)?;
                completed = Some((step, content));
            }
            BridgeFrame::SearchResult { hits, .. } => {
                if !request.search || search.hits.is_some() {
                    return Err(unavailable("an unexpected search result"));
                }
                search.hits = Some(hits);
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
                model_usage,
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
                let Some((mut step, _)) = completed else {
                    return Err(unavailable("the turn ended without a response"));
                };
                if request.search {
                    let Some(hits) = search.hits else {
                        return Err(unavailable(
                            "the CLI reported no result for the search the model asked for",
                        ));
                    };
                    // The result lists every model the turn called, the search's own inference
                    // included; the steps alone would leave that one out.
                    let listed = model_usage
                        .as_deref()
                        .filter(|models| !models.is_empty())
                        .map(usage_of_models);
                    if let Some(usage) = listed.or(search.usage.totals) {
                        step.response.usage = usage;
                        step.response.usage_reported = true;
                    }
                    // An empty hit list is judged by the caller, after the usage is counted: the
                    // inference was spent whether or not the search found anything.
                    search.usage.finished = true;
                    return Ok(Answered {
                        response: step.response,
                        hits,
                    });
                }
                return finish(
                    step,
                    request.schema.is_some(),
                    structured_output,
                    output_seen,
                )
                .map(|response| Answered {
                    response,
                    hits: Vec::new(),
                });
            }
            BridgeFrame::Rejected { reason, .. } => {
                return Err(unavailable(format!(
                    "the bridge refused the turn: {reason}"
                )));
            }
            BridgeFrame::Fatal { code, .. }
                if request.fork.is_some() && code == "fork_tool_request" =>
            {
                // The tool call came before the turn that holds it: the bridge has killed the CLI,
                // and the question ends as a refused call all the same.
                return Ok(Answered {
                    response: ChatResponse {
                        message: Message {
                            role: Role::Assistant,
                            content: vec![ContentBlock::ToolUse {
                                id: String::new(),
                                name: String::new(),
                                input: Value::Null,
                            }],
                        },
                        usage: Usage::default(),
                        usage_reported: false,
                        finish_reason: FinishReason::ToolUse,
                    },
                    hits: Vec::new(),
                });
            }
            BridgeFrame::Fatal { code, message, .. } => {
                return Err(unavailable(format!(
                    "the bridge stopped ({code}): {message}"
                )));
            }
            BridgeFrame::InputConsumed { .. } | BridgeFrame::InputObserved { .. } => {}
            BridgeFrame::ForeignRejected { .. } => {
                return Err(unavailable(
                    "an auxiliary session reported a rejected tool batch, which only a run's session does",
                ));
            }
            other @ (BridgeFrame::Hello { .. }
            | BridgeFrame::Ready { .. }
            | BridgeFrame::Bye
            | BridgeFrame::LoginUrl { .. }
            | BridgeFrame::LoginDone { .. }) => {
                return Err(unavailable(format!("unexpected frame {other:?}")));
            }
        }
    }
}

/// The response of a fork that asked for a tool: the call, as the model made it, and nothing run.
fn tool_request(content: &[Value], usage: &Value) -> ChatResponse {
    let blocks = content
        .iter()
        .filter(|block| block["type"] == "tool_use")
        .map(|block| {
            let name = block["name"].as_str().unwrap_or_default();
            ContentBlock::ToolUse {
                id: block["id"].as_str().unwrap_or_default().to_owned(),
                name: name
                    .strip_prefix(convert::TOOL_PREFIX)
                    .unwrap_or(name)
                    .to_owned(),
                input: block["input"].clone(),
            }
        })
        .collect();
    let (usage, usage_reported) = convert::usage_of(usage);
    ChatResponse {
        message: Message {
            role: Role::Assistant,
            content: blocks,
        },
        usage,
        usage_reported,
        finish_reason: FinishReason::ToolUse,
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
