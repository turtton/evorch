//! The provider client of the `agent-sdk` backend of `anthropic-subscription`
//! (ADR 0048). It serves one host inference step per request from the run's
//! resident Claude Agent SDK session and never executes a tool: a batch of calls is
//! handed to the host as one finished assistant message, the SDK stays blocked on
//! them, and each result is given back only when the host asks for its next
//! inference.

use std::{
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::SystemTime,
};

use async_trait::async_trait;
use event_bus::EventBus;
use futures_util::StreamExt;
use tokio::sync::mpsc;

use super::{
    auth::{AccountId, LiveProfile},
    billing,
    bundle::BridgeBundle,
    convert::{self, HostResult, Input, Queued, WindowSeen},
    efforts,
    hub::{self, Reservation, RunSession, StagedCandidate, Taken, WorkDir},
    input_report::ImageWatch,
    intent, limits,
    managed::{ManagedProfile, Readiness},
    protocol::{self, BridgeFrame},
    rejection,
    resident::{self, ResidentPermit},
    session::{
        BridgeConfig, BridgeError, BridgeSession, HostProc, LoopbackUpstream, ProcSource, Retired,
        StartTrace,
    },
    signals, stop,
    store::{self, RunDir},
    unknown_outcome::{self, Unknown},
};
use crate::{
    ChatRequest, ChatResponse, ContentBlock, LaunchAdmission, LaunchTicket, PreparedLaunch,
    ProviderAuth, ProviderCapabilities, ProviderClient, ProviderError, QueuedLaunch,
    ResidentLaunchHost, Role, StreamEvent, SummaryBoundaryHost,
    observe::AttemptObserver,
    sdk_boundary::{BoundaryFact, ClaimedBoundary, SdkBoundary},
    stream::DeltaStream,
};

const PROVIDER_LABEL: &str = "claude";
const PROTOCOL_LABEL: &str = "claude-agent-sdk";
/// The instructions of an auxiliary request that carries none of its own (a title): the session
/// needs a non-empty system prompt, and the request is left as the caller wrote it.
const AUXILIARY_INSTRUCTIONS: &str =
    "You answer one short request. Reply with only what the user message asks for.";
/// The account every offline launch runs as: the dummy credential of the loopback mock.
pub const OFFLINE_ACCOUNT_ID: &str = "offline-dummy";

/// How a profile's sessions authenticate and where they may go. Exactly one of the two; there is
/// no value that is both, and neither carries a destination other than the official ones (live)
/// or a loopback mock (offline).
#[derive(Debug, Clone)]
pub enum SdkLaunch {
    /// The dummy credential and the loopback mock upstream. The upstream must be a loopback
    /// address.
    Offline { addr: SocketAddr, ca: PathBuf },
    /// The dedicated profile's credential store and the official destinations. The run is
    /// bound to `expected`: the account the user chose for a new run (a resumed run is
    /// judged against its saved binding too). It is never taken from the current credential.
    Live { store: PathBuf, expected: AccountId },
    /// As [`Self::Live`] for the measurement of stage 2 (a person starts it; no configuration
    /// reaches it): a credential that had to be refreshed while a session started ends the
    /// launch before any input is handed over, where the product starts it once more.
    LiveMeasured { store: PathBuf, expected: AccountId },
    /// The managed profile of a provider signed in from the product (ADR 0048, sign-in): the
    /// account and the store are the ones its directory holds **when a request needs them**, so
    /// that a sign-in made while the core runs takes effect without a restart. It is resolved to
    /// [`Self::Live`] by the client before anything is launched; [`SdkSettings::account_id`] is
    /// not read for it.
    Managed { profile: ManagedProfile },
}

/// What a profile selects: which bundle runs, and how its sessions authenticate.
#[derive(Debug, Clone)]
pub struct SdkSettings {
    pub profile: String,
    /// A non-secret identifier of the account the profile signs in as. A session is
    /// resumed only under the account that created it.
    pub account_id: String,
    pub models: Vec<String>,
    pub bundle_dir: PathBuf,
    pub launch: SdkLaunch,
}

pub struct ClaudeAgentSdkClient {
    pub(super) settings: SdkSettings,
    event_bus: Option<Arc<EventBus>>,
    /// The account a managed profile first showed. Only a success is kept here: a profile that
    /// is not signed in yet is asked again at every request, so signing in takes effect at once.
    pinned: std::sync::OnceLock<AccountId>,
}

impl ClaudeAgentSdkClient {
    /// Builds the client without starting anything: no process exists until an
    /// agent request of a run needs one.
    pub fn new(settings: SdkSettings, event_bus: Option<Arc<EventBus>>) -> Self {
        Self {
            settings,
            event_bus,
            pinned: std::sync::OnceLock::new(),
        }
    }

    /// Checks, without starting anything, that the bundle and (but for a managed profile, whose
    /// account is not known until it signs in) the upstream are acceptable.
    fn check_static(&self) -> Result<(), ProviderError> {
        open_pinned_bundle(&self.settings.bundle_dir)
            .map_err(|error| unavailable(format!("the bundle is refused: {error}")))?;
        if !matches!(self.settings.launch, SdkLaunch::Managed { .. }) {
            launch_target(&self.settings)?;
        }
        Ok(())
    }

    /// What a managed profile says now, read from its directory each time. The first account it
    /// shows is kept; a record that later says another is unreadable, not a new binding.
    fn managed_readiness(&self, profile: &ManagedProfile) -> Readiness {
        let readiness = profile.readiness(self.pinned.get());
        if let Readiness::Ready(account) = &readiness
            && self.pinned.get_or_init(|| account.clone()) != account
        {
            return Readiness::RecordUnreadable;
        }
        readiness
    }

    /// The settings a launch runs under: the profile's own, or for a managed profile the live
    /// ones of the account it is signed in as.
    ///
    /// # Errors
    /// A managed profile that is not signed in, or whose record cannot be trusted.
    fn resolved(&self) -> Result<SdkSettings, ProviderError> {
        let SdkLaunch::Managed { profile } = &self.settings.launch else {
            return Ok(self.settings.clone());
        };
        match self.managed_readiness(profile) {
            Readiness::Ready(account) => Ok(SdkSettings {
                account_id: account.as_str().to_owned(),
                launch: SdkLaunch::Live {
                    store: profile.store(),
                    expected: account,
                },
                ..self.settings.clone()
            }),
            Readiness::SignInRequired { .. } => Err(unavailable(
                event_bus::setup_required::sign_in_required(&self.settings.profile),
            )),
            Readiness::BindingLost | Readiness::RecordUnreadable => Err(unavailable(
                event_bus::setup_required::sign_in_unusable(&self.settings.profile),
            )),
        }
    }

    fn validate(request: &ChatRequest) -> Result<(String, Generation), ProviderError> {
        let Some(observation) = &request.observation else {
            return Err(unavailable("a request needs the run it belongs to"));
        };
        if observation.purpose != event_bus::RequestPurpose::Agent {
            return Err(unavailable(format!(
                "it serves a run's own inference only, not {} requests",
                observation.purpose.as_str()
            )));
        }
        if request.output_schema.is_some()
            || request.service_tier.is_some()
            || request.access_program.is_some()
            || request.tool_choice.is_some()
        {
            return Err(unavailable(
                "structured output, service tiers, access programs and tool-choice limits cannot be honoured",
            ));
        }
        Ok((observation.run_id.clone(), Generation::of(request)?))
    }

    /// A title, a routing question, an escalation review, a user simulation or a judging: one
    /// answer from a disposable session of its own (see [`super::auxiliary`]). Whatever this
    /// client cannot serve exactly as asked is refused here, before anything is created.
    async fn auxiliary(&self, request: &ChatRequest) -> Result<DeltaStream, ProviderError> {
        let Some(observation) = &request.observation else {
            return Err(unavailable("a request needs the run it belongs to"));
        };
        let review = observation.purpose == event_bus::RequestPurpose::EscalationReview;
        // A user simulation and a judging (an evaluation's own requests, owned by a synthetic run
        // id) are served like a review: only with their schema, as the structured output.
        let structured = review
            || matches!(
                observation.purpose,
                event_bus::RequestPurpose::UserSimulation | event_bus::RequestPurpose::Judging
            );
        if request.service_tier.is_some()
            || request.access_program.is_some()
            || request.tool_choice.is_some()
            || !request.tools.is_empty()
        {
            return Err(unavailable(
                "service tiers, access programs, tool-choice limits and tools cannot be honoured on an auxiliary request",
            ));
        }
        let schema = match (&request.output_schema, structured) {
            (Some(schema), true) => Some(schema.schema.clone()),
            (None, false) => None,
            (None, true) => {
                return Err(unavailable(format!(
                    "a {} request is served only with a structured output; its schema was dropped, and it is never sent as a prompt alone",
                    observation.purpose.as_str()
                )));
            }
            (Some(_), false) => {
                return Err(unavailable(format!(
                    "structured output is served for an escalation review, a user simulation and a judging only, not for {} requests",
                    observation.purpose.as_str()
                )));
            }
        };
        let generation = Generation::of(request)?;
        let mut system = convert::system_text(&request.messages);
        if system.trim().is_empty() {
            system = AUXILIARY_INSTRUCTIONS.to_owned();
        }
        let mut users = request
            .messages
            .iter()
            .filter(|message| message.role != Role::System);
        let (Some(only), None) = (users.next(), users.next()) else {
            return Err(unavailable(
                "an auxiliary request is exactly one user message",
            ));
        };
        let mut user = String::new();
        for block in &only.content {
            let ContentBlock::Text { text } = block else {
                return Err(unavailable("an auxiliary request carries text only"));
            };
            user.push_str(text);
        }
        if only.role != Role::User || user.trim().is_empty() {
            return Err(unavailable(
                "an auxiliary request is one non-empty user message",
            ));
        }
        let response = super::auxiliary::ask(
            &self.resolved()?,
            super::auxiliary::Request {
                owner: observation.run_id.clone(),
                run_owned: review,
                model: request.model.clone(),
                system,
                user,
                schema,
                search: false,
                usage_sink: None,
                generation,
                fork: None,
            },
        )
        .await?;
        Ok(Box::pin(futures_util::stream::once(async move {
            Ok(StreamEvent::Completed { response })
        })))
    }

    /// A side question (`/btw`): the last user message of `request` is asked of a fork of the
    /// run's session at its last confirmed position (see [`super::fork`]). The conversation
    /// before it must be the one that position stands for, whatever else the request says.
    /// Whatever cannot be served exactly as asked is refused here, before anything is created.
    async fn side_question(
        &self,
        request: &ChatRequest,
        settled: bool,
    ) -> Result<ChatResponse, ProviderError> {
        let Some(observation) = &request.observation else {
            return Err(unavailable("a request needs the run it belongs to"));
        };
        if observation.purpose != event_bus::RequestPurpose::Btw {
            return Err(unavailable("only a side question is answered from a fork"));
        }
        if request.service_tier.is_some()
            || request.access_program.is_some()
            || request.output_schema.is_some()
            || !matches!(request.tool_choice, None | Some(crate::ToolChoice::None))
        {
            return Err(unavailable(
                "structured output, service tiers, access programs and tool-choice limits cannot be honoured on a side question",
            ));
        }
        if request.tools.is_empty() {
            return Err(unavailable(
                "a side question is answered with the run's tool catalog, and this request has none",
            ));
        }
        let generation = Generation::of(request)?;
        let system = convert::system_text(&request.messages);
        if system.trim().is_empty() {
            return Err(unavailable("the request carries no instructions"));
        }
        let conversation: Vec<&crate::Message> = request
            .messages
            .iter()
            .filter(|message| message.role != Role::System)
            .collect();
        let Some((question, history)) = conversation.split_last() else {
            return Err(unavailable("a side question has no question"));
        };
        let mut user = String::new();
        for block in &question.content {
            let ContentBlock::Text { text } = block else {
                return Err(unavailable("a side question carries text only"));
            };
            user.push_str(text);
        }
        if question.role != Role::User || user.trim().is_empty() {
            return Err(unavailable("a side question is one non-empty user message"));
        }
        super::auxiliary::ask(
            &self.resolved()?,
            super::auxiliary::Request {
                owner: observation.run_id.clone(),
                run_owned: true,
                model: request.model.clone(),
                system,
                user,
                schema: None,
                search: false,
                usage_sink: None,
                generation,
                fork: Some(super::auxiliary::ForkStart {
                    catalog: convert::catalog_of(&request.tools),
                    catalog_digest: convert::catalog_digest(&request.tools),
                    history: history
                        .iter()
                        .map(|message| convert::content_digest(message))
                        .collect(),
                    settled,
                }),
            },
        )
        .await
    }

    fn step_of(
        &self,
        request: &ChatRequest,
        run_id: String,
        generation: Generation,
        boundary: Option<ClaimedBoundary>,
    ) -> Result<Step, ProviderError> {
        Ok(Step {
            settings: self.resolved()?,
            run_id,
            generation,
            model: request.model.clone(),
            system: convert::system_text(&request.messages),
            tools: request.tools.clone(),
            messages: request
                .messages
                .iter()
                .filter(|message| message.role != Role::System)
                .cloned()
                .collect(),
            boundary,
            event_bus: self.event_bus.clone(),
            place: std::sync::Mutex::new(None),
        })
    }

    /// Starts a candidate session for the run at a summary boundary, without sending anything
    /// to it (ADR 0048 b2, S1-P). The request names what the candidate is started with: its
    /// model, instructions, tool catalog and generation settings, as the run's next request
    /// would. Its conversation is not read: the candidate gets no history.
    ///
    /// The run's slot is held first, so a request of the run or a second candidate is refused
    /// while this one exists. Whatever can be refused without touching the run's live session
    /// (the pinned bundle, the upstream, the request itself) is checked before it is stopped.
    /// A live session is then retired kill-first and its tree confirmed gone; only then is the
    /// candidate started, on a new SDK session ID and a private directory of its own. The run's
    /// copy and binding are not read, written or removed, and a failure at any point leaves
    /// them as they were and removes what the candidate had created.
    ///
    /// # Errors
    /// The request is not a run's agent request, another request or candidate of the run holds
    /// its slot, the live session could not be confirmed stopped, or the candidate could not
    /// be started.
    pub async fn stage_candidate(
        &self,
        request: &ChatRequest,
    ) -> Result<StagedCandidate, ProviderError> {
        let (run_id, generation) = Self::validate(request)?;
        if let Some(stopped) = billing::refusal(&run_id) {
            return Err(stopped);
        }
        let step = self.step_of(request, run_id, generation, None)?;
        // Refused here, before the slot is taken, so that a refusal never costs the run its
        // live session: whoever takes the slot and drops the session it holds ends it.
        if step.system.trim().is_empty() {
            return Err(unavailable("the request carries no instructions"));
        }
        let launchable = preflight(&step)?;
        let (reservation, taken) = hub::take(&step.run_id).await.map_err(unavailable)?;
        stage(&step, launchable, reservation, taken, None, &HostProc).await
    }

    /// [`SummaryBoundaryHost::stage_summary_boundary`] with the process table the old session's
    /// tree is observed through given: a fixture entry, so that a table that cannot be read
    /// (before the kill, or after a restart) is tested on a real session.
    ///
    /// # Errors
    /// As [`SummaryBoundaryHost::stage_summary_boundary`].
    pub async fn stage_summary_boundary_observing(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &SdkBoundary,
        proc: &dyn ProcSource,
    ) -> Result<StagedCandidate, ProviderError> {
        self.stage_summary(request, before, boundary, false, proc, None)
            .await
    }

    /// `launch` is the preparation marker and the granted place of a restart summary that waited
    /// for its place (see [`ResidentLaunchHost::stage_summary_placed`]): only a boundary of the
    /// same run that carries a restart fact takes it, and the candidate launches on that place.
    async fn stage_summary(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &SdkBoundary,
        open_batch: bool,
        proc: &dyn ProcSource,
        launch: Option<(hub::PrepareGuard, ResidentPermit)>,
    ) -> Result<StagedCandidate, ProviderError> {
        let (run_id, generation) = Self::validate(request)?;
        if launch
            .as_ref()
            .is_some_and(|(guard, _)| guard.run_id() != run_id)
        {
            return Err(unavailable(format!(
                "{run_id}: the launch was prepared for another run"
            )));
        }
        if let Some(stopped) = billing::refusal(&run_id) {
            return Err(stopped);
        }
        if boundary.run_id() != run_id {
            return Err(unavailable("the boundary belongs to another run"));
        }
        let facts = SummaryFacts::of(boundary)?;
        if launch.is_some() && facts.restart.is_none() && facts.finished.is_none() {
            return Err(unavailable(
                "a granted place is for the summary of a restart or of a finished run only; nothing was staged",
            ));
        }
        let step = self.step_of(request, run_id, generation, None)?;
        if step.system.trim().is_empty() {
            return Err(unavailable("the request carries no instructions"));
        }
        // The first request of a session that holds nothing must be deliverable as it stands.
        let after: Vec<&crate::Message> = step.messages.iter().collect();
        convert::plan(&after, &[], &[])?;
        let before: Vec<&crate::Message> = before
            .iter()
            .filter(|message| message.role != Role::System)
            .collect();
        let launchable = preflight(&step)?;
        let (guard, place) = launch.unzip();
        // A restart summary is a recovery: it goes through the gate, which refuses a run that is
        // not recovered now and lets one recovery of the run be under way at a time. Its mark is
        // kept by the candidate that is returned. So is the continuation of a finished run.
        let (recovery, reservation, taken) = if facts.restart.is_some() || facts.finished.is_some()
        {
            let (recovery, reservation, taken) =
                hub::take_for_recovery(&step.run_id, guard.as_ref())
                    .await
                    .map_err(|refusal| gate_error(&step, refusal))?;
            (Some(recovery), reservation, taken)
        } else {
            let (reservation, taken) = match &guard {
                Some(guard) => hub::take_prepared(guard).await,
                None => hub::take(&step.run_id).await,
            }
            .map_err(unavailable)?;
            (None, reservation, taken)
        };
        drop(guard);
        *step
            .place
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = place;
        let summary = Summary {
            boundary_id: boundary.id(),
            checkpoint: facts.checkpoint,
            member: facts.member,
            before: &before,
            after: &after,
            open_batch,
            seal: facts.seal,
            completed: facts.completed.map(|(calls, _)| calls),
            restart_copy: facts.restart_copy,
            restart: facts.restart,
            catalog_only: facts.catalog_only,
            evidence: facts.evidence,
            finished: facts.finished,
            held: facts.held,
            provenance: facts.provenance,
        };
        let observed = hub::stage_source_override(&step.run_id);
        let proc = observed.as_deref().unwrap_or(proc);
        let candidate = stage(&step, launchable, reservation, taken, Some(summary), proc).await?;
        Ok(match recovery {
            Some(recovery) => candidate.with_recovery(recovery),
            None => candidate,
        })
    }
}

#[async_trait]
impl SummaryBoundaryHost for ClaudeAgentSdkClient {
    async fn stage_summary_boundary(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &SdkBoundary,
    ) -> Result<StagedCandidate, ProviderError> {
        self.stage_summary(request, before, boundary, false, &HostProc, None)
            .await
    }

    /// The record of the run refuses it as it refuses any boundary staged over a session that
    /// waits on a tool batch (see [`intent::IntentRefusal`]); the same checks as the
    /// completed-turn boundary otherwise.
    async fn stage_summary_boundary_over_open_batch(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &SdkBoundary,
    ) -> Result<StagedCandidate, ProviderError> {
        self.stage_summary(request, before, boundary, true, &HostProc, None)
            .await
    }

    async fn restart_summary_finding(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &SdkBoundary,
    ) -> Result<Option<crate::sdk_boundary::Finding>, ProviderError> {
        let (run_id, generation) = Self::validate(request)?;
        if boundary.run_id() != run_id {
            return Err(unavailable("the boundary belongs to another run"));
        }
        let restart = boundary.facts().iter().find_map(|fact| match fact {
            BoundaryFact::Planned(fact)
            | BoundaryFact::Cold(fact)
            | BoundaryFact::Unactivated { restart: fact, .. } => Some(fact),
            _ => None,
        });
        let unactivated = boundary
            .facts()
            .iter()
            .any(|fact| matches!(fact, BoundaryFact::Unactivated { .. }));
        let completed = boundary.facts().iter().find_map(|fact| match fact {
            BoundaryFact::CompletedBatch { calls, .. } => Some(calls.as_slice()),
            _ => None,
        });
        let step = self.step_of(request, run_id, generation, None)?;
        if step.system.trim().is_empty() {
            return Ok(None);
        }
        let before: Vec<&crate::Message> = before
            .iter()
            .filter(|message| message.role != Role::System)
            .collect();
        // Only the restart's own boundary (a lone planned or cold restart) may replace a record
        // whose copy cannot be trusted; a restore, a seal, a batch or a request with no restart
        // is judged by its own request as before.
        let copy_entry = matches!(
            boundary.facts(),
            [BoundaryFact::Planned(_) | BoundaryFact::Cold(_)]
        );
        // The run's slot is held while its record is read, so that no request of the run changes
        // it meanwhile (and no other recovery of the run starts, see the gate); a live session is
        // no restart's record and is left alone. The recovery mark is let go of last.
        let (_recovery, reservation, taken) = hub::take_for_recovery(&step.run_id, None)
            .await
            .map_err(|refusal| gate_error(&step, refusal))?;
        if let Taken::Session(session) = taken {
            reservation.put(session);
            return Ok(None);
        }
        restart_finding(
            &step,
            &before,
            &convert::digest(&[&step.system]),
            &convert::catalog_digest(&step.tools),
            restart,
            completed,
            unactivated,
            copy_entry,
        )
    }

    async fn member_summary_grounded(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &SdkBoundary,
    ) -> Result<bool, ProviderError> {
        let (run_id, generation) = Self::validate(request)?;
        if boundary.run_id() != run_id {
            return Err(unavailable("the boundary belongs to another run"));
        }
        if boundary.member().is_none() {
            return Ok(false);
        }
        let step = self.step_of(request, run_id, generation, None)?;
        if step.system.trim().is_empty() {
            return Ok(false);
        }
        // Looked at between requests: a session in the slot is one that moves in place or is
        // refused at the request, never one a summary replaces.
        let (reservation, taken) = hub::take(&step.run_id).await.map_err(unavailable)?;
        if let Taken::Session(session) = taken {
            reservation.put(session);
            return Ok(false);
        }
        drop(reservation);
        let before: Vec<&crate::Message> = before
            .iter()
            .filter(|message| message.role != Role::System)
            .collect();
        let system_digest = convert::digest(&[&step.system]);
        let catalog_digest = convert::catalog_digest(&step.tools);
        match refused_attempt_ground(&step, &before, &system_digest, &catalog_digest) {
            Ok(_) => Ok(true),
            // This process saw the request refused and the session gone, and its copy (or
            // record) cannot take a summary: the run stops here, with the reason. It is not
            // handed to the resume judgement, which would carry the old session on.
            Err(
                why @ (Ungrounded::Copy(_)
                | Ungrounded::BaselineIsNotTheRecords
                | Ungrounded::Refused(_)),
            ) => Err(unavailable(format!(
                "{} was refused for certain and its session is gone, but its old copy cannot take a summary boundary for the next member: {why}; nothing was sent. Recovery: the run keeps its recorded history; start it again from that history or continue it on the member whose session it holds",
                step.run_id
            ))),
            // No evidence of a refusal: a member switch goes on as it did (in place or refused).
            Err(why) => {
                tracing::debug!(run = %step.run_id, %why, "no summary follows this member switch");
                Ok(false)
            }
        }
    }
}

/// Why a role-chain member switch has no refused attempt to summarize after.
#[derive(Debug, thiserror::Error)]
enum Ungrounded {
    #[error("the core's session services are not installed")]
    NoHost,
    #[error("no attempt of the run was refused for certain by this process")]
    NoRefusedAttempt,
    #[error("the run has no session record")]
    NoRecord,
    #[error("the session record is not the refused session's")]
    OtherSession,
    #[error(
        "the request has the profile and the settings of the session: it is not a member switch"
    )]
    SameSettings,
    #[error("a summary boundary of the run is not finished")]
    BoundaryOpen,
    #[error("{0}")]
    Refused(store::Refusal),
    #[error("the bundle is refused: {0}")]
    Bundle(ProviderError),
    #[error(
        "the session's copy is not the confirmed position without an assistant message the host did not receive: {0}"
    )]
    Copy(store::RefusedCopyFault),
    #[error("the position the refused attempt was checked against is not the one the record holds")]
    BaselineIsNotTheRecords,
}

/// The record a role-chain member switch may summarize, with no live session: the run's last
/// ordinary attempt was refused for certain (this process saw a 429 with nothing of an answer
/// and then saw the session's tree gone), so the entries the SDK's copy holds beyond the
/// confirmed position are the refused input and nothing else, and the unanswered batch of an
/// open turn, if there is one, is answered in full by the host. Everything else the record
/// is judged on stays as for a resume: ownership, profile, account, tool catalog, versions
/// and that the host history extends what it confirmed. Only the member's own settings differ,
/// its profile among them: a record of another profile is judged as the refused session's own
/// (see [`judged_owner`]), since the session was launched under that identity.
fn refused_attempt_ground(
    step: &Step,
    before: &[&crate::Message],
    system_digest: &str,
    catalog_digest: &str,
) -> Result<store::Binding, Ungrounded> {
    let host = hub::host_services().ok_or(Ungrounded::NoHost)?;
    let noted = hub::refused_attempt(&step.run_id).ok_or(Ungrounded::NoRefusedAttempt)?;
    let run_dir = host.run_dir(&step.run_id);
    let binding = run_dir
        .read()
        .map_err(Ungrounded::Refused)?
        .ok_or(Ungrounded::NoRecord)?;
    if !is_refused_record(&binding, &noted) {
        return Err(Ungrounded::OtherSession);
    }
    if binding.awaiting.is_some()
        || run_dir
            .read_intent()
            .map_err(|_| Ungrounded::BoundaryOpen)?
            .is_some()
    {
        return Err(Ungrounded::BoundaryOpen);
    }
    if !is_refused_member(&binding, step, system_digest) {
        return Err(Ungrounded::SameSettings);
    }
    // The old copy is discarded, never resumed, and the summary is made from the host's record
    // alone, so it is checked for two things only: that it is readable and holds the position the
    // host confirmed at the start of the turn, and that after that position it holds no assistant
    // message the host did not receive (other than the CLI's own record of the API error). What
    // the host sent is not compared with it.
    let home = run_dir.home_of(&binding);
    store::check_refused_copy(
        &home.config_dir(),
        &binding.session_id,
        &noted.base,
        &noted.received,
    )
    .map_err(Ungrounded::Copy)?;
    let recorded_position_matches = if noted.open_batch.is_empty() {
        binding.sdk.as_ref() == Some(&noted.base)
    } else {
        binding.sdk.is_none() && binding.pending == noted.open_batch
    };
    if !recorded_position_matches {
        return Err(Ungrounded::BaselineIsNotTheRecords);
    }
    let judged = without_the_refused_turn(&binding, &noted.open_batch)?;
    let verified = noted.base;
    match judge_with(
        step,
        &judged,
        before,
        system_digest,
        catalog_digest,
        None,
        None,
        true,
        judged_owner(&step.settings.profile, &noted.profile, &noted.account),
        || store::Transcript::Found(verified),
    ) {
        Ok(Ok(_)) => Ok(binding),
        Ok(Err(refusal))
            if matches!(
                &refusal.cause,
                store::Cause::Candidate(store::Candidate {
                    reason: store::Reason::CompletedBatch,
                    catalog_changed: false,
                })
            ) =>
        {
            Ok(binding)
        }
        Ok(Err(refusal)) => Err(Ungrounded::Refused(refusal)),
        Err(error) => Err(Ungrounded::Bundle(error)),
    }
}

/// Whether `binding` is the record the refused session left: the session, and the profile and
/// account it was launched under, all as this process noted them when it saw the 429.
fn is_refused_record(binding: &store::Binding, noted: &hub::Refused) -> bool {
    binding.session_id == noted.session_id
        && binding.profile == noted.profile
        && binding.account == noted.account
}

/// Whether the request is for another member than the refused session's: another profile or
/// other settings. Another account alone is not a member (the ordinary resume judgement refuses
/// it as `AccountChanged`).
fn is_refused_member(binding: &store::Binding, step: &Step, system_digest: &str) -> bool {
    binding.profile != step.settings.profile
        || binding.model != step.model
        || binding.system_digest != system_digest
        || binding.max_output_tokens != step.generation.max_output_tokens
        || binding.effort != step.generation.effort
}

/// The identity the old record is judged under, when the request is for another profile: the
/// refused session's own, so that the profile and account check passes for the record only
/// because it is the refused session's (checked by [`is_refused_record`]). `None` for the same
/// profile, where the request's own identity is judged and an account that changed stops it.
fn judged_owner<'a>(
    step_profile: &str,
    profile: &'a str,
    account: &'a str,
) -> Option<(&'a str, &'a str)> {
    (profile != step_profile).then_some((profile, account))
}

/// The record a refused attempt is judged on: the turn it was refused for certain left its own
/// record of being sent, and only that attempt, at the position it began at (the caller has
/// matched the record's position with it), may be judged without it. With an open batch no turn was
/// recorded, so a record that says one was is not the one this attempt left.
fn without_the_refused_turn(
    binding: &store::Binding,
    open_batch: &[String],
) -> Result<store::Binding, Ungrounded> {
    if binding.in_flight.is_some() && !open_batch.is_empty() {
        return Err(Ungrounded::BaselineIsNotTheRecords);
    }
    Ok(store::Binding {
        in_flight: None,
        ..binding.clone()
    })
}

/// What a boundary the host asks to stage names. A host compaction is one fact. The restart of a
/// run that stopped sealed on a tool wait is three: the restart that found it, the seal (the
/// calls of the wait) and the checkpoint the host summary commits. Nothing else is a reason to
/// replace a session's history in this build.
struct SummaryFacts<'a> {
    checkpoint: &'a str,
    /// The role-chain member a compaction was required for (7b), whose old session is the one a
    /// refused attempt left (see [`refused_attempt_ground`]).
    member: Option<&'a str>,
    /// The calls of the wait the run was sealed on, for a restart's summary.
    seal: Option<&'a [String]>,
    /// The calls of the tool batch a restarted run stopped after, finished on the host and never
    /// returned to the SDK session (U3), and the safe point it stopped at.
    completed: Option<(&'a [String], crate::sdk_boundary::StopPoint)>,
    /// A restart with no seal and no batch: the run's record is judged for a missing copy,
    /// another writer's version or a copy that cannot be trusted (the only things beside a sealed
    /// wait or a completed batch a restart's summary replaces).
    restart_copy: bool,
    restart: Option<&'a crate::sdk_boundary::RestartFact>,
    /// The restored run had no restart activation and its saved session was started with another
    /// tool catalog: the record is judged for that difference alone (the restart fact then proves
    /// nothing), and the token of the record the fact's old build was read from is `evidence`.
    catalog_only: bool,
    evidence: Option<&'a str>,
    /// The boundary continues a run that had finished, in place: the run holds no session.
    finished: Option<crate::sdk_boundary::FinishedFact>,
    /// The facts a refusal of an unconfirmed stop keeps (see [`Summary::held`]).
    held: Vec<BoundaryFact>,
    provenance: hub::Provenance,
}

impl<'a> SummaryFacts<'a> {
    fn of(boundary: &'a SdkBoundary) -> Result<Self, ProviderError> {
        let (mut checkpoint, mut seal, mut restart, mut member, mut completed) =
            (None, None, None, None, None);
        let mut unactivated = None;
        let mut finished = None;
        for fact in boundary.facts() {
            match fact {
                BoundaryFact::Compaction { checkpoint: named } => checkpoint = Some(named.as_str()),
                BoundaryFact::Finished(fact) => finished = Some(*fact),
                BoundaryFact::Seal { calls } if !calls.is_empty() => seal = Some(calls.as_slice()),
                BoundaryFact::CompletedBatch { calls, stopped_at } => {
                    completed = Some((calls.as_slice(), *stopped_at));
                }
                BoundaryFact::Planned(fact) | BoundaryFact::Cold(fact) => restart = Some(fact),
                BoundaryFact::Unactivated {
                    restart: fact,
                    evidence,
                } => {
                    restart = Some(fact);
                    unactivated = Some(evidence.as_deref());
                }
                BoundaryFact::Member { to } => member = Some(to.as_str()),
                BoundaryFact::Seal { .. } => {
                    return Err(unavailable(
                        "only a host compaction or the restart of a sealed tool wait can replace a session's history in this build",
                    ));
                }
                BoundaryFact::Restored(_) => {
                    return Err(unavailable(
                        "a run restored with catalog evidence resumes its own session; it is never a reason to replace its history",
                    ));
                }
            }
        }
        let checkpoint = checkpoint.ok_or_else(|| {
            unavailable("a summary boundary names the checkpoint the host committed")
        })?;
        if seal.is_some() && restart.is_none() {
            return Err(unavailable(
                "a sealed tool wait is summarized only at the restart that found it",
            ));
        }
        if completed.is_some() && restart.is_none() {
            return Err(unavailable(
                "a completed tool batch is summarized only at the restart that found it",
            ));
        }
        if member.is_some() && (restart.is_some() || seal.is_some() || completed.is_some()) {
            return Err(unavailable(
                "a role-chain member switch is summarized only with its compaction, not with a restart in this build",
            ));
        }
        if finished.is_some()
            && (member.is_some()
                || restart.is_some()
                || seal.is_some()
                || completed.is_some()
                || unactivated.is_some())
        {
            return Err(unavailable(
                "the continuation of a finished run is summarized only with its compaction, never with a restart or a member switch",
            ));
        }
        Ok(Self {
            checkpoint,
            member,
            seal,
            completed,
            restart_copy: restart.is_some() && seal.is_none() && completed.is_none(),
            restart,
            catalog_only: unactivated.is_some(),
            evidence: unactivated.flatten(),
            finished,
            held: boundary
                .facts()
                .iter()
                .filter(|fact| {
                    matches!(
                        fact,
                        BoundaryFact::Planned(_)
                            | BoundaryFact::Cold(_)
                            | BoundaryFact::Seal { .. }
                            | BoundaryFact::CompletedBatch { .. }
                    )
                })
                .cloned()
                .collect(),
            provenance: hub::Provenance {
                reasons: boundary
                    .kinds()
                    .into_iter()
                    .map(|kind| kind.as_str().to_owned())
                    .collect(),
                // A run without an activation names its old build only once the record it was
                // read from is the record judged (see `sent_build_of`).
                old_build: restart
                    .filter(|_| unactivated.is_none())
                    .and_then(|fact| fact.old_build.clone()),
                new_build: restart.and_then(|fact| fact.new_build.clone()),
                finding: completed
                    .map(|(_, stop)| format!("completed_batch:{}", stop.as_str()))
                    .or_else(|| {
                        finished
                            .is_some_and(|fact| fact.last_request_unknown)
                            .then(|| "last_request_unknown".to_owned())
                    }),
                old_catalog: None,
                new_catalog: None,
            },
        })
    }
}

/// What the host asked for in generation settings, as far as the SDK can honour it.
/// A setting it cannot honour is refused before anything is sent, never ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Generation {
    /// The CLI's output cap (`CLAUDE_CODE_MAX_OUTPUT_TOKENS`); `None` keeps its own.
    pub max_output_tokens: Option<u64>,
    /// The SDK's `effort` option; `None` keeps its own.
    pub effort: Option<String>,
}

impl Generation {
    fn of(request: &ChatRequest) -> Result<Self, ProviderError> {
        if request.temperature.is_some() {
            return Err(unavailable(
                "a temperature cannot be honoured (the SDK has no such option); remove it from this profile's role or category",
            ));
        }
        if let Some(limit) = request.max_tokens {
            let upper = limits::output_upper(&request.model);
            if limit == 0 {
                return Err(unavailable(
                    "an output limit of 0 tokens cannot be honoured",
                ));
            }
            if limit > upper {
                return Err(unavailable(format!(
                    "the output limit {limit} exceeds {upper}, the most Claude Code {} sends for {}; it would lower it silently, so lower the limit of this model's preset",
                    limits::PINNED_CLAUDE_CODE,
                    request.model
                )));
            }
        }
        let effort = effort_for(&request.model, request.reasoning_effort.as_deref())?;
        Ok(Self {
            max_output_tokens: request.max_tokens,
            effort,
        })
    }
}

/// The reasoning effort as the SDK's `effort` option takes it. Only the syntax is judged here;
/// whether the model takes the level is judged against the launched session's own report (see
/// [`efforts::judge`]).
pub(super) fn effort_for(
    model: &str,
    level: Option<&str>,
) -> Result<Option<String>, ProviderError> {
    let Some(level) = level else {
        return Ok(None);
    };
    if !limits::SDK_EFFORTS.contains(&level) {
        return Err(ProviderError::Request(efforts::syntax_refusal(
            model, level,
        )));
    }
    Ok(Some(level.to_owned()))
}

pub(super) fn unavailable(detail: impl std::fmt::Display) -> ProviderError {
    ProviderError::Request(format!("Claude Agent SDK backend: {detail}"))
}

/// Opens the bundle the core trusts and checks that its Claude Code is the build the
/// generation-limit tables describe. Nothing is started before both hold.
pub fn open_pinned_bundle(dir: &std::path::Path) -> Result<BridgeBundle, String> {
    let bundle = if super::bundles_outside_the_store_allowed() {
        BridgeBundle::open(dir)
    } else {
        BridgeBundle::open_trusted(dir)
    }
    .map_err(|error| error.to_string())?;
    limits::ensure_table_matches(bundle.claude_code_version())?;
    Ok(bundle)
}

#[async_trait]
impl ProviderClient for ClaudeAgentSdkClient {
    fn summary_boundary_host(&self) -> Option<&dyn SummaryBoundaryHost> {
        Some(self)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: true,
            tool_use: true,
            reasoning: true,
        }
    }

    /// Whether the SDK can give an escalation review its answer as a validated structured output
    /// (the CLI's own output format, on a disposable session). This is decided before anything is
    /// sent: a client that cannot is never sent a request with its schema dropped.
    fn supports_structured_output(&self) -> bool {
        super::structured_output_supported()
    }

    /// The CLI's own `WebSearch`, on a disposable session of its own (ADR 0048 §4).
    fn hosted_web_search(&self) -> Option<&dyn crate::HostedWebSearch> {
        super::web_search_supported().then_some(self as &dyn crate::HostedWebSearch)
    }

    fn answers_side_questions_by_fork(&self) -> bool {
        true
    }

    async fn answer_side_question(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
        side: crate::SideQuestion,
    ) -> Result<ChatResponse, ProviderError> {
        self.side_question(request, side.settled).await
    }

    /// A step already reached the SDK once the stream starts, and the SDK has its own
    /// notion of failure: a second attempt here would repeat a send that may have
    /// had effects. Failures go to routing as they are.
    fn retry_policy(&self) -> crate::RetryPolicy {
        crate::RetryPolicy::no_retry()
    }

    /// What [`Generation::of`] refuses for this request's settings: the same text the send
    /// fails with, before anything is started or sent.
    fn generation_refusal(&self, request: &ChatRequest) -> Option<String> {
        match Generation::of(request) {
            Ok(_) => None,
            Err(ProviderError::Request(reason)) => Some(reason),
            Err(_) => None,
        }
    }

    /// A managed profile is set up once it is signed in; what the directory says is read now
    /// (a stat and a 64-byte record), never kept, so the answer follows a sign-in at once.
    fn setup_readiness(&self) -> Result<(), crate::SetupProblem> {
        let SdkLaunch::Managed { profile } = &self.settings.launch else {
            return Ok(());
        };
        let name = &self.settings.profile;
        match self.managed_readiness(profile) {
            Readiness::Ready(_) => Ok(()),
            Readiness::SignInRequired { .. } => Err(crate::SetupProblem {
                reason: event_bus::setup_required::sign_in_required(name),
            }),
            Readiness::BindingLost | Readiness::RecordUnreadable => Err(crate::SetupProblem {
                reason: event_bus::setup_required::sign_in_unusable(name),
            }),
        }
    }

    /// The configured models, after checking that the bundle and the upstream are
    /// acceptable. Nothing is started and nothing leaves the machine: a profile whose
    /// bundle is refused is unavailable, and the other profiles are unaffected.
    async fn list_models(
        &self,
        _auth: &ProviderAuth,
    ) -> Result<Option<Vec<String>>, ProviderError> {
        self.check_static()?;
        if hub::host_services().is_none() {
            return Err(unavailable(
                "the core has not installed its process ledger and session directory",
            ));
        }
        Ok(Some(self.settings.models.clone()))
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        let mut stream = self.stream(auth, request).await?;
        while let Some(event) = stream.next().await {
            if let StreamEvent::Completed { response } = event? {
                return Ok(response);
            }
        }
        Err(unavailable("the step ended without a response"))
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        self.stream_with(request, None).await
    }

    fn resident_launch_host(&self) -> Option<&dyn ResidentLaunchHost> {
        Some(self)
    }
}

#[async_trait]
impl ResidentLaunchHost for ClaudeAgentSdkClient {
    fn prepare_launch(&self, run_id: &str) -> Option<crate::client::PrepareGuard> {
        hub::prepare_launch(run_id).map(crate::client::LaunchPart::new)
    }

    fn admit_or_queue(&self, run_id: &str) -> LaunchAdmission {
        match resident::admit_or_queue(run_id) {
            resident::Admission::Admitted(permit) => {
                LaunchAdmission::Admitted(crate::client::LaunchPart::new(permit))
            }
            resident::Admission::Queued(ticket) => {
                LaunchAdmission::Queued(LaunchTicket::new(QueuedPlace(ticket)))
            }
        }
    }

    fn admit_or_queue_unbounded(&self, run_id: &str) -> LaunchAdmission {
        match resident::admit_or_queue_unbounded(run_id) {
            resident::Admission::Admitted(permit) => {
                LaunchAdmission::Admitted(crate::client::LaunchPart::new(permit))
            }
            resident::Admission::Queued(ticket) => {
                LaunchAdmission::Queued(LaunchTicket::new(QueuedPlace(ticket)))
            }
        }
    }

    async fn stage_summary_placed(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &SdkBoundary,
        launch: PreparedLaunch,
    ) -> Result<StagedCandidate, ProviderError> {
        let PreparedLaunch { guard, place } = launch;
        let (Ok(guard), Ok(place)) = (
            guard.into_inner::<hub::PrepareGuard>(),
            place.into_inner::<ResidentPermit>(),
        ) else {
            return Err(unavailable(
                "the launch was prepared by another provider client",
            ));
        };
        self.stage_summary(
            request,
            before,
            boundary,
            false,
            &HostProc,
            Some((guard, place)),
        )
        .await
    }

    async fn stream_placed(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
        launch: PreparedLaunch,
    ) -> Result<DeltaStream, ProviderError> {
        let PreparedLaunch { guard, place } = launch;
        let (Ok(guard), Ok(place)) = (
            guard.into_inner::<hub::PrepareGuard>(),
            place.into_inner::<ResidentPermit>(),
        ) else {
            return Err(unavailable(
                "the launch was prepared by another provider client",
            ));
        };
        self.stream_with(request, Some((guard, place))).await
    }
}

/// The queue entry of a request that waits for a resident place (see [`resident::Ticket`]).
struct QueuedPlace(resident::Ticket);

impl QueuedLaunch for QueuedPlace {
    fn wait(
        &mut self,
    ) -> futures_core::future::BoxFuture<'_, Result<crate::client::LaunchPlace, String>> {
        Box::pin(async move {
            self.0
                .wait()
                .await
                .map(crate::client::LaunchPart::new)
                .map_err(|stall| stall.to_string())
        })
    }

    fn withdraw(&mut self) -> bool {
        self.0.withdraw()
    }
}

impl ClaudeAgentSdkClient {
    /// [`ProviderClient::stream`], for a request that may come with the launch it was prepared
    /// and granted a place for (see [`ResidentLaunchHost`]): its take of the run's slot is the one
    /// the marker lets by, and the place goes to the step's launch.
    async fn stream_with(
        &self,
        request: &ChatRequest,
        launch: Option<(hub::PrepareGuard, ResidentPermit)>,
    ) -> Result<DeltaStream, ProviderError> {
        crate::message::video::check_unsupported(request)?;
        if request.observation.as_ref().is_some_and(|observation| {
            matches!(
                observation.purpose,
                event_bus::RequestPurpose::Title
                    | event_bus::RequestPurpose::Routing
                    | event_bus::RequestPurpose::EscalationReview
                    | event_bus::RequestPurpose::UserSimulation
                    | event_bus::RequestPurpose::Judging
            )
        }) {
            return self.auxiliary(request).await;
        }
        let (run_id, generation) = Self::validate(request)?;
        if launch
            .as_ref()
            .is_some_and(|(guard, _)| guard.run_id() != run_id)
        {
            return Err(unavailable(format!(
                "{run_id}: the launch was prepared for another run"
            )));
        }
        if let Some(stopped) = billing::refusal(&run_id) {
            return Err(stopped);
        }
        let boundary = request
            .sdk_boundary
            .as_ref()
            .map(|boundary| {
                let member = request
                    .observation
                    .as_ref()
                    .and_then(|observation| observation.cache_observation.as_ref())
                    .and_then(|observation| observation.member());
                boundary.claim(&run_id, member)
            })
            .transpose()
            .map_err(unavailable)?;
        let (guard, place) = launch.unzip();
        let (reservation, taken) = match &guard {
            Some(guard) => hub::take_prepared(guard).await,
            None => hub::take(&run_id).await,
        }
        .map_err(unavailable)?;
        let step = self.step_of(request, run_id, generation, boundary)?;
        match (&taken, place) {
            (Taken::Absent, place) => {
                *step
                    .place
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = place;
            }
            (Taken::Session(_), place) => {
                debug_assert!(
                    place.is_none(),
                    "a request that was prepared for a new session met a live one"
                );
                drop(place);
            }
        }
        drop(guard);
        let observer = AttemptObserver::new(
            self.event_bus.clone(),
            PROVIDER_LABEL,
            Some(self.settings.profile.clone()),
            PROTOCOL_LABEL,
            request.model.clone(),
            true,
            request.observation.clone(),
        );
        let (tx, rx) = mpsc::channel(64);
        let task = tokio::spawn(drive(step, reservation, taken, observer, tx));
        Ok(Box::pin(TaskStream { rx, task }))
    }
}

/// The events of a step. Dropping it abandons the step and, with it, the session.
struct TaskStream {
    rx: mpsc::Receiver<Result<StreamEvent, ProviderError>>,
    task: tokio::task::JoinHandle<()>,
}

impl futures_core::Stream for TaskStream {
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(context)
    }
}

impl Drop for TaskStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Step {
    settings: SdkSettings,
    run_id: String,
    model: String,
    system: String,
    generation: Generation,
    tools: Vec<crate::ToolSpec>,
    /// The conversation without the instructions.
    messages: Vec<crate::Message>,
    /// The continuation boundary this step was accepted for, if the host declared one.
    boundary: Option<ClaimedBoundary>,
    event_bus: Option<Arc<EventBus>>,
    /// The place a request that waited for it was granted (see [`ResidentLaunchHost`]): the
    /// launch of this step's session takes it, so that it is never admitted a second time.
    place: std::sync::Mutex<Option<ResidentPermit>>,
}

/// How a failed step is known to have ended with the model having done nothing for it. Only a
/// refusal the provider can name qualifies; an end of the stream, a timeout and a failure after
/// any output are outcomes unknown, whatever else they look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rejection {
    /// The bridge turned the turn away before it reached the CLI.
    BeforeSend,
    /// The API answered 429 and no output of that request had been seen (the delivery of an earlier call is not).
    RateLimited,
}

/// What a failed turn result says: a 429 is the API's refusal of the request itself, so with
/// nothing of an answer seen the model did no work and the request can be made again. Any other
/// status, and a 429 after output, leaves the outcome unknown.
fn turn_rejection(api_error_status: Option<u16>, output_seen: bool) -> Option<Rejection> {
    (api_error_status == Some(429) && !output_seen).then_some(Rejection::RateLimited)
}

/// What the bridge's refusal of a turn says: it never reached the CLI, so with nothing seen the
/// model did no work.
fn bridge_rejection(output_seen: bool) -> Option<Rejection> {
    (!output_seen).then_some(Rejection::BeforeSend)
}

/// A step that did not complete. `rejection` is set only for a confirmed refusal; `keep` hands
/// back a session that nothing was written to, so that the run's slot is not left without it.
/// `api_refused` is an ordinary request's refusal by the API before any output (a 400 to 403),
/// which leaves nothing unknown. `unknown` is set where a failure after the first write leaves
/// the request's outcome unknown: `drive`, after the observer was told the error as it was,
/// turns it into the error routing never moves on from (see [`unknown_outcome::convert`]).
struct StepFailure {
    error: ProviderError,
    rejection: Option<Rejection>,
    api_refused: bool,
    unknown: Option<Unknown>,
    keep: Option<Box<RunSession>>,
}

impl From<ProviderError> for StepFailure {
    fn from(error: ProviderError) -> Self {
        Self {
            error,
            rejection: None,
            api_refused: false,
            unknown: None,
            keep: None,
        }
    }
}

const fn unknown_of(input: InputKind) -> Unknown {
    match input {
        InputKind::Turn => Unknown::Turn,
        InputKind::Results => Unknown::Results,
        InputKind::Release => Unknown::Release,
    }
}

/// The failure of the write of an ordinary request's input (a turn or an input queued with
/// results). The first request of a boundary (`unsent`) is unknown whatever failed; any other
/// request only when the pipe itself failed after the credential check passed. A refusal before
/// anything was written (the check, a stream over a limit, a retired session) stays as it is.
fn write_failure(
    unsent: Option<&intent::IntentKey>,
    kind: InputKind,
    error: BridgeError,
) -> StepFailure {
    let pipe_failed = matches!(error, BridgeError::Protocol(protocol::ProtocolError::Io(_)));
    let unknown = match unsent {
        Some(key) => Some(Unknown::FirstRequest {
            checkpoint: key.checkpoint.clone(),
        }),
        None => pipe_failed.then(|| unknown_of(kind)),
    };
    StepFailure {
        unknown,
        ..StepFailure::from(bridge_error(error))
    }
}

/// A failure of a request that was written to, after its pump: unless it is a confirmed refusal
/// (a rejection, or the API's own refusal of an ordinary request), its outcome is unknown.
fn mark_unknown(failure: StepFailure, input: InputKind) -> StepFailure {
    if failure.unknown.is_some() || failure.rejection.is_some() || failure.api_refused {
        return failure;
    }
    StepFailure {
        unknown: Some(unknown_of(input)),
        ..failure
    }
}

/// Tells the user which restart a refused resume belongs to. A diagnostic event, never part
/// of the error the run ends with.
fn report_boundary_finding(step: &Step) {
    let (Some(bus), Some(diagnosis)) = (
        step.event_bus.as_ref(),
        step.boundary.as_ref().and_then(ClaimedBoundary::diagnosis),
    ) else {
        return;
    };
    bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
        source: "providers.claude_agent_sdk".into(),
        severity: event_bus::DiagnosticSeverity::Warning,
        code: event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE.into(),
        detail: diagnosis.to_string(),
        run_id: Some(step.run_id.clone()),
        thread_id: None,
        call_id: None,
    }));
}

/// Tells the user that a session was continued across a boundary, and how. A diagnostic
/// event, never part of anything the model reads.
fn report_transition(step: &Step, transition: &store::Transition) {
    let Some(bus) = step.event_bus.as_ref() else {
        return;
    };
    let named = |value: &Option<String>| value.clone().unwrap_or_else(|| "unknown".to_owned());
    let detail = match transition.method {
        store::Method::ResumeCurrentCatalog => format!(
            "boundary {} of {} ({}): session {} resumed in place with the current tool catalog \
             (build {} -> {}, catalog {} -> {}); history, permissions and settings are unchanged",
            transition.boundary_id,
            step.run_id,
            transition.reasons.join("+"),
            transition.session_id,
            named(&transition.old_build),
            named(&transition.new_build),
            named(&transition.old_catalog),
            named(&transition.new_catalog),
        ),
        store::Method::ResumeNewMember => format!(
            "boundary {} of {} ({}): session {} resumed in place for member {} \
             (model {} -> {}, instructions {} -> {}); history, tool results, permissions and tool catalog are unchanged",
            transition.boundary_id,
            step.run_id,
            transition.reasons.join("+"),
            transition.session_id,
            named(&transition.member),
            named(&transition.old_model),
            named(&transition.new_model),
            named(&transition.old_system_digest),
            named(&transition.new_system_digest),
        ),
        store::Method::HostSummary => format!(
            "boundary {} of {} ({}): session {} replaced by {} from host checkpoint {}; {}",
            transition.boundary_id,
            step.run_id,
            transition.reasons.join("+"),
            named(&transition.replaced),
            transition.session_id,
            named(&transition.checkpoint),
            hub::unchanged_clause(
                transition.old_catalog.as_deref(),
                transition.new_catalog.as_deref()
            ),
        ),
    };
    bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
        source: "providers.claude_agent_sdk".into(),
        severity: event_bus::DiagnosticSeverity::Info,
        code: event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY.into(),
        detail,
        run_id: Some(step.run_id.clone()),
        thread_id: None,
        call_id: None,
    }));
}

async fn drive(
    step: Step,
    reservation: Reservation,
    taken: Taken,
    mut observer: AttemptObserver,
    tx: mpsc::Sender<Result<StreamEvent, ProviderError>>,
) {
    // An explicit effort is judged against what the session of this request reports, so the
    // attempt starts once its session is decided (see `run_step`); a refusal by that report
    // happens before the attempt began and leaves no event behind.
    if step.generation.effort.is_none() {
        observer.emit_started();
    }
    match run_step(&step, taken, &mut observer, &tx).await {
        Ok((mut session, response, first_request)) => {
            if !response.usage_reported {
                observer.mark_usage_missing();
            }
            observer.emit_completed(&response.usage, response.finish_reason.clone());
            if let Err(error) = persist(&mut session, true)
                && first_request
            {
                // The answer is the host's and is delivered, never asked for again; what is
                // left on disk still says the first request had started, so a restart before
                // the next save refuses this run instead of sending it again. The boundary is
                // not durably complete, and the lead and the user are told so.
                report_boundary_record_not_saved(&step, &session, &error);
            }
            // Idle again before the host sees the response, so its next request
            // finds the session in its place. A position both sides confirmed is also
            // where a side question may fork from.
            let fork = fork_point_of(&session);
            reservation.put_confirmed(session, fork);
            let _ = tx.send(Ok(StreamEvent::Completed { response })).await;
        }
        Err(failure) => {
            let StepFailure {
                error,
                keep,
                unknown,
                ..
            } = failure;
            report_boundary_finding(&step);
            // The observer is told what happened; only what is delivered to routing is made the
            // error that is never sent again or moved to another member.
            let before_the_attempt = !observer.started();
            if !(before_the_attempt && matches!(error, ProviderError::CapabilityRefused { .. })) {
                observer.ensure_started();
                observer.emit_failed(&error);
            }
            let error = match unknown {
                Some(unknown) => unknown_outcome::convert(error, &unknown),
                None => error,
            };
            // A session that nothing was written to goes back to its slot: it still holds the
            // run (a boundary's first request is not lost to a failure before it was sent).
            match keep {
                Some(session) => reservation.put(session),
                None => drop(reservation),
            }
            let _ = tx.send(Err(error)).await;
        }
    }
}

/// The position both sides confirmed at the end of the step the session just completed, as
/// the place a side question may fork from. `None` while a tool batch is open or when the copy
/// could not be vouched for.
fn fork_point_of(session: &RunSession) -> Option<hub::ForkPoint> {
    let (sdk, extent) = session.sdk.clone().zip(session.copy.clone())?;
    if !session.pending.is_empty() {
        return None;
    }
    let identity = &session.identity;
    Some(hub::ForkPoint {
        session_id: identity.session_id.clone(),
        config_dir: session.run_dir.config_dir(),
        extent,
        sdk,
        host: store::HostPosition {
            messages: session.contents.len(),
            fingerprint: store::fingerprint(&session.contents),
        },
        key: hub::ForkKey {
            profile: identity.profile.clone(),
            account: identity.account.clone(),
            versions: identity.versions.clone(),
            model: identity.model.clone(),
            system_digest: identity.system_digest.clone(),
            catalog_digest: identity.catalog_digest.clone(),
            generation: identity.generation.clone(),
        },
    })
}

/// Records the position both sides have just confirmed. A failure is logged, not
/// fatal to the step that already ran: the older record on disk then names a position
/// the host is past, and a resume from it is refused instead of guessing.
fn persist(session: &mut RunSession, reread: bool) -> std::io::Result<()> {
    if reread {
        session.sdk = confirm_position(session);
    }
    let binding = session.binding(std::process::id());
    session.record_dir().write(&binding).inspect_err(|error| {
        tracing::warn!(
            %error,
            run = %binding.run_id,
            "the Claude Agent SDK session record could not be saved; the run cannot be resumed after a restart"
        );
    })
}

/// The SDK position to record for the step the host has just confirmed. A position is
/// confirmed only at the end of a turn, once the transcript copy holds the whole of the
/// response the SDK reported; while a tool batch is open, or if the copy is behind, there is
/// none, and the record written says so (a resume of it is refused).
fn confirm_position(session: &mut RunSession) -> Option<store::SdkPosition> {
    let confirmed = session.confirmed.take();
    session.copy = None;
    if !session.pending.is_empty() {
        return None;
    }
    let (message_id, blocks) = confirmed?;
    match store::confirmed_copy(
        &session.run_dir.config_dir(),
        &session.identity.session_id,
        &message_id,
        &blocks,
    ) {
        Ok((position, extent)) => {
            session.copy = Some(extent);
            Some(position)
        }
        Err(why) => {
            tracing::warn!(
                run = %session.identity.run_id,
                %why,
                "the SDK transcript copy cannot be vouched for after this step; the run cannot be resumed after a restart"
            );
            None
        }
    }
}

/// A refusal to resume, as the error the run ends with: the reason and the way out
/// are in the text the lead and the user see, and in the log.
///
/// The text is the same with or without a boundary: it becomes the run's terminal reason and
/// so reaches a parent's model input. When the request carries a boundary, a missing copy or
/// a version difference is recorded against it instead, and [`report_boundary_finding`]
/// shows it to the user as a diagnostic.
fn refused(step: &Step, refusal: store::Refusal) -> ProviderError {
    let run_id = &step.run_id;
    let diagnosis = step
        .boundary
        .as_ref()
        .zip(refusal.finding())
        .map(|(boundary, finding)| boundary.diagnose(finding));
    tracing::warn!(run = run_id, reason = %refusal.reason, boundary = ?diagnosis.as_ref().map(|d| &d.boundary_id), "a Claude Agent SDK session cannot be resumed");
    unavailable(format!("{run_id} cannot be resumed: {refusal}"))
}

async fn run_step(
    step: &Step,
    taken: Taken,
    observer: &mut AttemptObserver,
    tx: &mpsc::Sender<Result<StreamEvent, ProviderError>>,
) -> Result<(Box<RunSession>, ChatResponse, bool), StepFailure> {
    // An ordinary request of the run starts: a refused attempt noted before it has had its use
    // (the member switch it was kept for has been decided), and must not ground a later failure.
    hub::clear_refused_attempt(&step.run_id);
    let catalog = convert::catalog_of(&step.tools);
    let catalog_digest = convert::catalog_digest(&step.tools);
    if step.system.trim().is_empty() {
        return Err(unavailable("the request carries no instructions").into());
    }
    if step
        .tools
        .iter()
        .any(|tool| tool.name == crate::SDK_UNAVAILABLE_TOOL)
    {
        return Err(unavailable(format!(
            "the tool catalog holds the reserved name {}",
            crate::SDK_UNAVAILABLE_TOOL
        ))
        .into());
    }
    let system_digest = convert::digest(&[&step.system]);
    let conversation: Vec<&crate::Message> = step.messages.iter().collect();
    // A session that took the run over at a boundary and has not been sent its first request
    // holds nothing: if this request is for another target, the session is reclaimed and the
    // same boundary is completed on a session started for this one (see `open_session`).
    let taken = match taken {
        Taken::Session(session) if retargets(step, &session, &system_digest, &catalog_digest) => {
            reclaim_for_target(step, session, &conversation).await?;
            Taken::Absent
        }
        taken => taken,
    };
    // How the session came to serve this request decides what a rejected tool batch needs
    // before it may be held (see [`HoldFacts::blocks`]).
    let mut opened = match &taken {
        Taken::Session(_) => Opened::Taken,
        Taken::Absent => Opened::Started,
    };
    let mut session = match taken {
        Taken::Session(session) => {
            if member_switch(step, &session, &system_digest, &catalog_digest)? {
                opened = Opened::Moved;
                if session.held.is_some() {
                    return Err(unavailable(REJECTION_NOT_RELEASED).into());
                }
                // The session moves to another member of the same profile: its processes are
                // retired first (kill-first, the tree observed gone, its scratch directory and
                // relay socket removed), and only then does the run's own copy resume under the
                // member's model, settings and frozen instructions.
                let kept = session.retire_for_member_switch().await.map_err(|error| {
                    unavailable(format!(
                        "{} has a session that could not be confirmed stopped, so it does not move to the next member: {error}",
                        step.run_id
                    ))
                })?;
                // The run keeps its place across the switch: the session that replaces this one
                // takes it (see `launch_session`), and a waiter never does.
                if let Some(permit) = kept {
                    hub::hand_over(&step.run_id, permit);
                }
                open_session(
                    step,
                    catalog,
                    &catalog_digest,
                    &system_digest,
                    &conversation,
                )
                .await?
            } else {
                session
            }
        }
        Taken::Absent => {
            open_session(
                step,
                catalog,
                &catalog_digest,
                &system_digest,
                &conversation,
            )
            .await?
        }
    };
    if step.generation.effort.is_some() {
        observer.ensure_started();
    }
    if session.identity.profile != step.settings.profile
        || session.identity.model != step.model
        || session.identity.system_digest != system_digest
        || session.identity.catalog_digest != catalog_digest
        || session.identity.generation != step.generation
    {
        let identity = &session.identity;
        let effort_only = identity.profile == step.settings.profile
            && identity.model == step.model
            && identity.system_digest == system_digest
            && identity.catalog_digest == catalog_digest
            && identity.generation.max_output_tokens == step.generation.max_output_tokens;
        let error = if effort_only {
            ProviderError::Request(efforts::live_effort_fixed(
                identity.generation.effort.as_deref(),
                step.generation.effort.as_deref(),
            ))
        } else {
            unavailable(
                "the profile, model, instructions, tool catalog, output limit or reasoning effort changed under a live session; it \
                 cannot be reseeded in this build",
            )
        };
        return Err(untouched(error, session));
    }
    // A session that holds a rejected batch is asked for its one release and for nothing else:
    // the batch's calls are what the results of the request must answer.
    let held_ids = session
        .held
        .as_ref()
        .map(rejection::HeldRejection::call_ids);
    let plan = match convert::plan(
        &conversation,
        &session.history,
        held_ids.as_deref().unwrap_or(&session.pending),
    ) {
        Ok(plan) => plan,
        Err(error) if held_ids.is_some() => {
            tracing::warn!(run = %step.run_id, %error, "a held SDK rejection was asked for something other than its release");
            return Err(unavailable(REJECTION_NOT_RELEASED).into());
        }
        Err(error) => return Err(untouched(error, session)),
    };
    let release = match session.held.is_some() {
        true => Some(verify_release(step, &mut session, &plan, &conversation)?),
        false => None,
    };
    // From here the session is written to: the boundary's first request (B) is under way, and a
    // failure that is not a confirmed refusal leaves its outcome unknown.
    let unsent = match session.begin_first_request() {
        Ok(unsent) => unsent,
        Err(refusal) => {
            let error = unavailable(format!(
                "{} could not record that its summary boundary's first request is about to be sent, so nothing was sent: {refusal}",
                step.run_id
            ));
            return Err(untouched(error, session));
        }
    };
    let first_request = unsent.is_some();
    // A normal turn of a session with a position (a confirmed one, or the empty one of a session
    // started from nothing) is recorded durably before anything of it is written: a stop after
    // this leaves a record that is never resumed or summarized, so the turn is never sent a
    // second time. A failure here sends nothing.
    if records_turn(
        first_request,
        release.is_some(),
        session.turn_base().is_some(),
        matches!(plan.input, Input::Turn { .. }),
    ) {
        if let Err(error) = record_turn(&mut session) {
            let error = unavailable(format!(
                "{} could not record that its turn is about to be sent, so nothing was sent: {error}",
                step.run_id
            ));
            return Err(untouched(error, session));
        }
        #[cfg(feature = "live-test-endpoints")]
        super::wait_at_turn_write_for_tests().await;
    }
    let ground = RefusalGround::of(&session, &plan.input);
    let facts = HoldFacts {
        origin: origin_of(
            opened,
            first_request,
            session.started_empty && session.history.is_empty() && session.turns == 0,
        ),
        input: match (&plan.input, release.is_some()) {
            (_, true) => InputKind::Release,
            (Input::Turn { .. }, false) => InputKind::Turn,
            (Input::Results { .. }, false) => InputKind::Results,
        },
        position: match (&session.sdk, session.turn_base()) {
            (Some(_), _) => Position::Confirmed,
            (None, Some(_)) => Position::Empty,
            (None, None) => Position::None,
        },
        streak: release.as_ref().map_or(0, |held| held.streak),
        catalog_change: session.transition.as_ref().is_some_and(catalog_changed)
            || step
                .boundary
                .as_ref()
                .and_then(ClaimedBoundary::restart_tool_change)
                .is_some(),
        boundary_unacked: !first_request && session.started.is_some(),
        pinned: rejection::recognizes(session.bridge().identity()),
    };
    let mut outstanding = Vec::new();
    let mut awaiting_input = None;
    let mut images = ImageWatch::new(&step.run_id, step.event_bus.clone());
    match plan.input {
        Input::Results { .. } if release.is_some() => {
            // The one write of the release: nothing of it was written before the fence let it.
            let message_id = release
                .as_ref()
                .map(|held| held.message_id.clone())
                .expect("checked by the guard");
            session
                .bridge()
                .release_batch(&message_id)
                .await
                .map_err(|error| StepFailure {
                    unknown: Some(Unknown::Release),
                    ..StepFailure::from(bridge_error(error))
                })?;
        }
        Input::Turn { content, sent } => {
            session.turns += 1;
            let turn_id = format!("t{}", session.turns);
            session
                .bridge()
                .send_turn_blocks(&turn_id, &content)
                .await
                .map_err(|error| {
                    let failure = write_failure(unsent.as_ref(), InputKind::Turn, error);
                    if failure.unknown.is_none() {
                        forget_unprocessed_first_turn(&session);
                    }
                    failure
                })?;
            images.expect(&turn_id, &sent);
        }
        Input::Results { results, queued } => {
            if let Some(Queued { content, sent }) = queued {
                session.turns += 1;
                let input_id = format!("q{}", session.turns);
                session
                    .bridge()
                    .queue_input_blocks(&input_id, &content)
                    .await
                    .map_err(|error| write_failure(unsent.as_ref(), InputKind::Results, error))?;
                images.expect(&input_id, &sent);
                awaiting_input = Some(input_id);
            }
            outstanding = results;
        }
    }
    session.pending.clear();
    let session_id = session.identity.session_id.clone();
    let input = facts.input;
    let done = match pump(
        session.bridge(),
        PumpFor {
            run_id: &step.run_id,
            session_id: &session_id,
            billing_stop: matches!(step.settings.launch, SdkLaunch::Live { .. }),
            tools: &step.tools,
            foreign: ForeignPolicy {
                facts,
                catalog_digest: &catalog_digest,
                bus: step.event_bus.as_deref(),
            },
        },
        outstanding,
        awaiting_input,
        &mut images,
        observer,
        tx,
    )
    .await
    {
        Ok(done) => done,
        Err(failure) if release.is_some() => {
            // Whatever ended the request after the release was written, its outcome is unknown:
            // not a refusal that may be answered by another member, and never sent again.
            let StepFailure { error, .. } = failure;
            return Err(StepFailure {
                error,
                rejection: None,
                api_refused: false,
                unknown: Some(Unknown::Release),
                keep: None,
            });
        }
        Err(failure) => {
            if failure.rejection.is_some() || failure.api_refused {
                forget_unprocessed_first_turn(&session);
            }
            return Err(mark_unknown(
                after_refusal(step, session, unsent, ground, failure).await,
                input,
            ));
        }
    };
    // The answer is in: the save that follows (`drive`) is what clears the record of the turn.
    session.in_flight = None;
    let start = session.history.len();
    session.history.extend(plan.consumed);
    session.contents.extend(
        conversation[start..]
            .iter()
            .map(|message| convert::content_digest(message)),
    );
    session.history.push(convert::shape(&done.response.message));
    session
        .contents
        .push(convert::content_digest(&done.response.message));
    session.pending = done.calls;
    session.turn = ground.answered(done.confirmed.as_ref(), session.pending.is_empty());
    session.confirmed = done.confirmed;
    session.held = done.held;
    Ok((session, done.response, first_request))
}

/// Whether a request is recorded durably as about to be sent (see [`RunSession::begin_turn`]): an
/// ordinary turn (not a boundary's first request, a release or a tool result) of a session with a
/// position ([`RunSession::turn_base`]): a confirmed one, or the empty one of a session started
/// from nothing, whose first request would otherwise leave no record for the next core.
const fn records_turn(
    first_request: bool,
    releasing: bool,
    has_position: bool,
    is_turn: bool,
) -> bool {
    !first_request && !releasing && has_position && is_turn
}

fn record_turn(session: &mut RunSession) -> std::io::Result<()> {
    #[cfg(feature = "live-test-endpoints")]
    if super::request_record_fails() {
        return Err(std::io::Error::other(
            "the record of the turn was made to fail by a test",
        ));
    }
    session.begin_turn()
}

/// Removes the record a session started from nothing made of its first turn, for a turn known not
/// to have been processed: the next attempt or role-chain member of the run then starts as if
/// this session had never been. A record that cannot be removed stays, and nothing is sent again.
fn forget_unprocessed_first_turn(session: &RunSession) {
    if session.in_flight.is_none() || session.sdk.is_some() {
        return;
    }
    if let Err(error) = session.record_dir().remove_record() {
        tracing::warn!(
            %error,
            run = %session.identity.run_id,
            "the record of a refused first turn could not be removed"
        );
    }
}

const REJECTION_NOT_RELEASED: &str = "holds an SDK rejection that has not been released";

/// Whether the request is exactly the release of `calls`: the assistant message that ended the
/// previous step is unchanged (`last_digest`), and the only new input is the results of the CLI's
/// own rejection, one message per call in the held order, byte for byte, with nothing queued.
fn release_conforms(
    calls: &[rejection::HeldCall],
    history_len: usize,
    last_digest: Option<&String>,
    plan: &convert::Plan,
    conversation: &[&crate::Message],
) -> bool {
    let convert::Input::Results { results, queued } = &plan.input else {
        return false;
    };
    if queued.is_some() || results.len() != calls.len() || conversation.len() < history_len {
        return false;
    }
    let tail = &conversation[history_len..];
    let expected = rejection::result_messages(calls);
    let same_assistant = history_len
        .checked_sub(1)
        .and_then(|index| conversation.get(index))
        .zip(last_digest)
        .is_some_and(|(message, digest)| convert::content_digest(message) == *digest);
    same_assistant
        && tail.len() == expected.len()
        && tail.iter().zip(&expected).all(|(message, want)| {
            convert::content_digest(message) == convert::content_digest(want)
        })
}

/// The one release of a held rejected batch, before anything is written for it. The request must
/// carry exactly what the host recorded of the batch: the same assistant message that ended the
/// previous step, and as the only new input the results of the CLI's own rejection, one message
/// per call and nothing else. Then the held batch is consumed (it can be released once), the
/// runtime's fence (its permission to send, armed after the pair was saved) is asked, and only if
/// it says yes may the caller write. Every refusal leaves the session to be dropped, so the bridge
/// is killed and nothing is written to it.
fn verify_release(
    step: &Step,
    session: &mut RunSession,
    plan: &convert::Plan,
    conversation: &[&crate::Message],
) -> Result<rejection::HeldRejection, StepFailure> {
    let refuse = || StepFailure::from(unavailable(REJECTION_NOT_RELEASED));
    let Some(held) = session.held.as_ref() else {
        return Err(refuse());
    };
    if session.unsent.is_some()
        || session.started.is_some()
        || !session.pending.is_empty()
        || !release_conforms(
            &held.calls,
            session.history.len(),
            session.contents.last(),
            plan,
            conversation,
        )
    {
        return Err(refuse());
    }
    // Consumed once: nothing below may leave it to be used again.
    let held = session.held.take().ok_or_else(refuse)?;
    let Some(fence) = held.fence.as_ref() else {
        return Err(refuse());
    };
    if !fence.reserve() {
        tracing::warn!(run = %step.run_id, "the release of an SDK rejection was not permitted; nothing was written");
        return Err(refuse());
    }
    Ok(held)
}

fn has_tool_result(message: &crate::Message) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// A failure before anything was written to `session`. A session that took the run over at a
/// boundary and has not been sent its first request goes back to its slot with the error: it
/// still holds the run and the next request is its first. Any other session ends with the step,
/// as it always did.
fn untouched(error: ProviderError, session: Box<RunSession>) -> StepFailure {
    StepFailure {
        error,
        rejection: None,
        api_refused: false,
        unknown: None,
        keep: session.unsent.is_some().then_some(session),
    }
}

/// Whether a request is for another target than the session that has not been sent its first
/// request: another profile, account, model, instructions or generation settings, with the
/// same tool catalog (a catalog difference alone is never a reason to replace a session).
fn retargets(step: &Step, session: &RunSession, system_digest: &str, catalog_digest: &str) -> bool {
    let identity = &session.identity;
    session.unsent.is_some()
        && identity.catalog_digest == catalog_digest
        && (identity.profile != step.settings.profile
            || identity.account != step.settings.account_id
            || identity.model != step.model
            || identity.system_digest != system_digest
            || identity.generation != step.generation)
}

/// Reclaims the session of a boundary that was not sent its first request, for a request that
/// has another target. The request's conversation must still start from the projection the
/// boundary's session was started from, and its target must be launchable; nothing is stopped
/// otherwise, and the session stays the run's.
async fn reclaim_for_target(
    step: &Step,
    session: Box<RunSession>,
    conversation: &[&crate::Message],
) -> Result<(), StepFailure> {
    let Some(key) = session.unsent.as_ref().map(|awaiting| awaiting.key.clone()) else {
        return Ok(());
    };
    if session.restaged && step.boundary.is_some() {
        let identity = &session.identity;
        let items: Vec<&str> = [
            (identity.profile != step.settings.profile, "profile"),
            (identity.account != step.settings.account_id, "account"),
            (identity.model != step.model, "model"),
            (
                identity.system_digest != convert::digest(&[&step.system]),
                "instructions",
            ),
            (
                identity.generation != step.generation,
                "generation settings",
            ),
        ]
        .into_iter()
        .filter_map(|(differs, what)| differs.then_some(what))
        .collect();
        return Err(untouched(
            unavailable(format!(
                "{}: the first request after the completed summary boundary goes only to the session restaged for it ({}); it was not moved and nothing was sent",
                step.run_id,
                items.join(", ")
            )),
            session,
        ));
    }
    if !key.covers_projection(conversation) {
        return Err(untouched(
            unavailable(format!(
                "{} cannot move its summary boundary to another target: the conversation no longer starts from the checkpoint; nothing was stopped",
                step.run_id
            )),
            session,
        ));
    }
    if let Err(error) = preflight(step) {
        return Err(untouched(error, session));
    }
    let kept = session
        .reclaim_unsent(key, &HostProc)
        .await
        .map_err(|error| {
            unavailable(format!(
                "{} has a session that could not be reclaimed for the request's target: {error}",
                step.run_id
            ))
        })?;
    if let Some(permit) = kept {
        hub::hand_over(&step.run_id, permit);
    }
    Ok(())
}

/// The boundary a failed step may be made again on: only the boundary's first request (B), and
/// only when its refusal is confirmed. Anything else leaves nothing to reclaim.
fn reclaimable(
    unsent: Option<intent::IntentKey>,
    rejection: Option<Rejection>,
) -> Option<intent::IntentKey> {
    unsent.filter(|_| rejection.is_some())
}

/// What a refused request is checked against later, all of it stated by the host when it
/// happened and never read back from the copy: the turn the request belongs to (the position the
/// copy had when the turn began, and the assistant messages the host received in it since). A
/// turn that began without a confirmed position has no ground and is never one for a summary.
struct RefusalGround {
    turn: Option<store::OpenTurn>,
    /// The calls whose results the request carries (none for a new input).
    calls: Vec<String>,
}

impl RefusalGround {
    fn of(session: &RunSession, input: &Input) -> Self {
        match input {
            Input::Results { .. } => Self {
                turn: session.turn.clone(),
                calls: session.pending.clone(),
            },
            Input::Turn { .. } => Self {
                turn: session
                    .pending
                    .is_empty()
                    .then(|| session.turn_base())
                    .flatten()
                    .map(|base| store::OpenTurn {
                        base,
                        received: Vec::new(),
                    }),
                calls: Vec::new(),
            },
        }
    }

    /// The turn once this request was answered with the response `confirmed` (`None` when the
    /// answer ended the turn or the turn is not fully recorded).
    fn answered(
        self,
        confirmed: Option<&(String, Vec<String>)>,
        turn_over: bool,
    ) -> Option<store::OpenTurn> {
        if turn_over {
            return None;
        }
        let mut turn = self.turn?;
        turn.received.push(confirmed?.0.clone());
        Some(turn)
    }

    fn into_refused(
        self,
        session_id: String,
        profile: String,
        account: String,
    ) -> Option<hub::Refused> {
        let turn = self.turn?;
        Some(hub::Refused {
            session_id,
            profile,
            account,
            base: turn.base,
            received: turn.received,
            open_batch: self.calls,
        })
    }
}

/// Whether the session of a failed step is stopped kill-first and noted as refused: an ordinary
/// request (not the first request of a summary boundary, which is reclaimed instead) that the API
/// refused with a 429. A request the bridge turned away before the CLI got it is not one a
/// member switch summarizes after. A failure of unknown outcome never is.
fn retires_refused_session(
    unsent: Option<&intent::IntentKey>,
    rejection: Option<Rejection>,
) -> bool {
    unsent.is_none() && rejection == Some(Rejection::RateLimited)
}

/// A step that failed after its first write. If it was the boundary's first request (B) and
/// was refused for certain, the session is reclaimed and the boundary stays open (see
/// [`RunSession::reclaim_unsent`]): the request can be made again on a session started for the
/// target it then has. Anything else leaves the outcome unknown and the session is dropped; the
/// request is never made again.
async fn after_refusal(
    step: &Step,
    session: Box<RunSession>,
    unsent: Option<intent::IntentKey>,
    ground: RefusalGround,
    failure: StepFailure,
) -> StepFailure {
    let Some(key) = reclaimable(unsent.clone(), failure.rejection) else {
        if let Some(key) = unsent.as_ref() {
            return StepFailure {
                unknown: Some(Unknown::FirstRequest {
                    checkpoint: key.checkpoint.clone(),
                }),
                ..failure
            };
        }
        // An ordinary request refused for certain: its session ends here, kill-first and with its
        // tree seen gone, so that nothing of it can answer once routing moves the run to
        // another member, and this process knows the model did nothing for the input the copy
        // now holds (a role-chain member switch may summarize after it, see
        // `refused_attempt_ground`). Any other failure leaves the outcome unknown and the
        // session is dropped as it always was.
        if retires_refused_session(unsent.as_ref(), failure.rejection) {
            let identity = &session.identity;
            let (session_id, profile, account) = (
                identity.session_id.clone(),
                identity.profile.clone(),
                identity.account.clone(),
            );
            match session.retire_for_member_switch().await {
                Ok(kept) => {
                    // The member switch that follows keeps the run's place (a single try
                    // never waits, so a waiter would otherwise take it first).
                    if let Some(permit) = kept {
                        hub::hand_over(&step.run_id, permit);
                    }
                    if let Some(refused) = ground.into_refused(session_id, profile, account) {
                        hub::note_refused_attempt(&step.run_id, refused);
                    }
                }
                Err(error) => {
                    tracing::warn!(run = %step.run_id, %error, "a refused request's session could not be confirmed stopped");
                }
            }
        }
        return failure;
    };
    match session.reclaim_unsent(key, &HostProc).await {
        Ok(kept) => {
            if let Some(permit) = kept {
                hub::hand_over(&step.run_id, permit);
            }
        }
        Err(error) => {
            tracing::warn!(run = %step.run_id, %error, "a refused first request's session could not be reclaimed");
            report_warning(
                step,
                format!(
                    "{} was refused its first request after a summary boundary and its session could not be reclaimed: {error}",
                    step.run_id
                ),
            );
        }
    }
    failure
}

/// The first request of a summary boundary was answered, but the session record that would say
/// so could not be saved: the boundary is not durably complete. A diagnostic event (never part
/// of anything the model reads) names the boundary, the checkpoint, the session and what a
/// restart will do, so that the lead and the user see it apart from a boundary that completed.
fn report_boundary_record_not_saved(step: &Step, session: &RunSession, error: &std::io::Error) {
    let Some(bus) = step.event_bus.as_ref() else {
        return;
    };
    let (boundary, checkpoint) = session
        .transition
        .as_ref()
        .map(|transition| {
            (
                transition.boundary_id.as_str(),
                transition.checkpoint.as_deref().unwrap_or(""),
            )
        })
        .unwrap_or_default();
    bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
        source: "providers.claude_agent_sdk".into(),
        severity: event_bus::DiagnosticSeverity::Warning,
        code: event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY.into(),
        detail: format!(
            "boundary {boundary} of {} (checkpoint {checkpoint}) is not durably complete: session {} was answered its first request, but its session record could not be saved ({error}). The answer was delivered and the run goes on; until a later save succeeds, a restart stops this run because the record says the request had started (the outcome is then unknown), and nothing is sent again",
            step.run_id, session.identity.session_id
        ),
        run_id: Some(step.run_id.clone()),
        thread_id: None,
        call_id: None,
    }));
}

/// A warning for the user: a diagnostic event, never part of anything the model reads.
fn report_warning(step: &Step, detail: String) {
    if let Some(bus) = step.event_bus.as_ref() {
        bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "providers.claude_agent_sdk".into(),
            severity: event_bus::DiagnosticSeverity::Warning,
            code: event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE.into(),
            detail,
            run_id: Some(step.run_id.clone()),
            thread_id: None,
            call_id: None,
        }));
    }
}

/// The role-chain member the request's boundary names, if it names one.
fn boundary_member(step: &Step) -> Option<&str> {
    step.boundary
        .as_ref()?
        .facts()
        .iter()
        .find_map(|fact| match fact {
            crate::sdk_boundary::BoundaryFact::Member { to } => Some(to.as_str()),
            _ => None,
        })
}

/// Whether the live session moves to another role-chain member of its own profile (b2 plan P1):
/// the request's boundary names a member, and the model, instructions, output limit or reasoning
/// effort differ while the profile and the tool catalog do not. A session that differs in
/// anything else is left to the refusal below.
///
/// # Errors
/// The last turn of the session is not a completed one whose copy the host confirmed (a tool
/// batch is open, or the copy was not vouched for): moving would resume from a copy nothing
/// confirms, so the request is refused here, before the session is touched.
fn member_switch(
    step: &Step,
    session: &RunSession,
    system_digest: &str,
    catalog_digest: &str,
) -> Result<bool, ProviderError> {
    let completed = session.pending.is_empty() && session.sdk.is_some();
    moves_to_member(
        step,
        &session.identity,
        completed,
        system_digest,
        catalog_digest,
    )
}

fn moves_to_member(
    step: &Step,
    identity: &hub::Identity,
    completed: bool,
    system_digest: &str,
    catalog_digest: &str,
) -> Result<bool, ProviderError> {
    let settings_differ = identity.model != step.model
        || identity.system_digest != system_digest
        || identity.generation != step.generation;
    if !settings_differ
        || boundary_member(step).is_none()
        || identity.profile != step.settings.profile
        || identity.catalog_digest != catalog_digest
    {
        return Ok(false);
    }
    if !completed {
        return Err(unavailable(format!(
            "{} cannot move to the next member in place: its last turn is not a completed one that the session's copy is confirmed for; no tool was run again",
            step.run_id
        )));
    }
    Ok(true)
}

/// The session a request without a live one runs on: a resume of the run's own copy
/// when the host has a record of one, a new session when the run has no history, and
/// an explicit refusal otherwise. Nothing is launched before a resume is accepted.
async fn open_session(
    step: &Step,
    catalog: Vec<super::protocol::CatalogTool>,
    catalog_digest: &str,
    system_digest: &str,
    conversation: &[&crate::Message],
) -> Result<Box<RunSession>, ProviderError> {
    let has_history = conversation
        .iter()
        .any(|message| message.role != Role::User || has_tool_result(message));
    if !has_history {
        // Refuse input that cannot be delivered before anything is looked up or started.
        convert::plan(conversation, &[], &[])?;
    }
    let host = hub::host_services().ok_or_else(|| {
        unavailable("the core has not installed its process ledger and session directory")
    })?;
    let run_dir = host.run_dir(&step.run_id);
    let record = run_dir.read().map_err(|refusal| refused(step, refusal))?;
    // A boundary's record without the session record it belongs to cannot be settled or
    // completed: the run is refused, never started afresh (a boundary's first request has no
    // history in it, so a fresh session would send it as if nothing had happened).
    if record.is_none()
        && let Some(orphan) = run_dir
            .read_intent()
            .map_err(|refusal| intent_error(step, &refusal))?
    {
        return Err(intent_error(
            step,
            &intent::IntentRefusal::Mismatch {
                held: orphan.key.checkpoint,
                detail: "the run's session record is gone while its boundary record remains"
                    .to_owned(),
            },
        ));
    }
    // A boundary that began to replace this run's session and did not finish: no new launch
    // (this resume included) goes on before what it recorded of the old tree is seen gone, and
    // a session that was stopped with calls waiting is not resumed at all. The one record that
    // lets a request go on is that of a boundary whose session was reclaimed before its first
    // request: this request is that first request, and the boundary is completed for it.
    let settled = intent::settle(
        &run_dir,
        &step.run_id,
        record.as_ref(),
        &HostProc,
        &intent::Purpose::Request {
            after: conversation,
        },
    )
    .map_err(|refusal| intent_error(step, &refusal))?;
    if let intent::Settled::Held(intent) | intent::Settled::Committed(intent) = settled {
        return start_unsent(
            step,
            catalog,
            catalog_digest,
            system_digest,
            &run_dir,
            record.as_ref(),
            *intent,
        )
        .await;
    }
    let Some(binding) = record else {
        if has_history {
            return Err(refused(step, store::missing_record(&step.run_id)));
        }
        return start_session(step, catalog, catalog_digest, system_digest, Launch::Fresh).await;
    };
    let alive = |pid: u32| super::alive::process_exists(pid);
    if let Some(awaiting) = binding
        .judge_awaiting(&step.run_id, std::process::id(), &alive, conversation)
        .map_err(|refusal| refused(step, refusal))?
    {
        // The session that was started for the boundary's first request was not sent it; this
        // request is that request, on a new session from the same checkpoint.
        intent::restart_awaiting(&awaiting, &HostProc, conversation)
            .map_err(|refusal| intent_error(step, &refusal))?;
        let boundary_id = binding
            .transition
            .as_ref()
            .map(|transition| transition.boundary_id.clone())
            .unwrap_or_default();
        let intent = intent::Intent::new(
            &binding.run_id,
            &boundary_id,
            awaiting.key,
            Some((&binding.session_id, &[], false)),
            awaiting.tree,
            true,
        );
        return start_unsent(
            step,
            catalog,
            catalog_digest,
            system_digest,
            &run_dir,
            Some(&binding),
            intent,
        )
        .await;
    }
    let shapes: Vec<String> = conversation.iter().map(|m| convert::shape(m)).collect();
    let contents: Vec<String> = conversation
        .iter()
        .map(|m| convert::content_digest(m))
        .collect();
    // A run restored without an activation proves its change of catalog only for the very record
    // it derived it from, and never beside a restart's own evidence.
    let restart_tool_change = step
        .boundary
        .as_ref()
        .and_then(ClaimedBoundary::restart_tool_change);
    let restored = restart_tool_change
        .is_none()
        .then(|| restored_change(step, &binding))
        .flatten();
    let catalog_fact = restart_tool_change.or(restored);
    // Whatever this finds, a refusal ends the request here: nothing has been launched, sent
    // or dispatched, and the next request of the run is judged again from the record.
    let resume = judge_record(
        step,
        &binding,
        &run_dir.home_of(&binding),
        conversation,
        system_digest,
        catalog_digest,
        restored,
    )?;
    if let Some(earlier) = resume.earlier_protocol {
        tracing::info!(
            run = %step.run_id,
            earlier,
            "resuming a session record written under another frame protocol; the next save names the current one"
        );
    }
    // What the host added since the confirmed position must be plain new input: a tail the
    // session did not produce (the host is ahead of an older record) is refused, not replayed.
    convert::plan(conversation, &shapes[..binding.host.messages], &[])
        .map_err(|error| refused(step, store::stale_record(&step.run_id, &error.to_string())))?;
    let mut session = start_session(
        step,
        catalog,
        catalog_digest,
        system_digest,
        Launch::Resume {
            id: &binding.session_id,
            current_system: resume.current_system,
            home: binding.home.as_deref(),
        },
    )
    .await?;
    session.history = shapes[..binding.host.messages].to_vec();
    session.contents = contents[..binding.host.messages].to_vec();
    session.turns = binding.turns;
    session.sdk = binding.sdk.clone();
    session.transition = binding.transition.clone();
    let mut carried = None;
    if let (true, Some(change), Some(boundary)) =
        (resume.catalog_changed, catalog_fact, step.boundary.as_ref())
    {
        carried = Some(store::Transition {
            boundary_id: boundary.id().to_owned(),
            method: store::Method::ResumeCurrentCatalog,
            reasons: boundary
                .facts()
                .iter()
                .map(|fact| fact.kind().as_str().to_owned())
                .collect(),
            old_build: change.old_build.clone(),
            new_build: change.new_build.clone(),
            old_catalog: change.old_catalog.clone(),
            new_catalog: change.new_catalog.clone(),
            old_catalog_digest: binding.catalog_digest.clone(),
            new_catalog_digest: catalog_digest.to_owned(),
            session_id: binding.session_id.clone(),
            host_messages: binding.host.messages,
            sdk_entries: binding.sdk.as_ref().map(|position| position.entries),
            member: None,
            old_model: None,
            new_model: None,
            old_system_digest: None,
            new_system_digest: None,
            replaced: None,
            checkpoint: None,
            finding: None,
        });
    }
    if let (true, Some(boundary)) = (resume.member_changed, step.boundary.as_ref()) {
        debug_assert!(carried.is_none());
        // The judgement never lets a member switch carry a catalog change, so nothing is
        // carried here and the record names the member's change alone.
        carried = Some(store::Transition {
            boundary_id: boundary.id().to_owned(),
            method: store::Method::ResumeNewMember,
            reasons: boundary
                .facts()
                .iter()
                .map(|fact| fact.kind().as_str().to_owned())
                .collect(),
            old_build: None,
            new_build: None,
            old_catalog: None,
            new_catalog: None,
            old_catalog_digest: binding.catalog_digest.clone(),
            new_catalog_digest: catalog_digest.to_owned(),
            session_id: binding.session_id.clone(),
            host_messages: binding.host.messages,
            sdk_entries: binding.sdk.as_ref().map(|position| position.entries),
            member: boundary_member(step).map(str::to_owned),
            old_model: Some(binding.model.clone()),
            new_model: Some(step.model.clone()),
            old_system_digest: Some(binding.system_digest.clone()),
            new_system_digest: Some(system_digest.to_owned()),
            replaced: None,
            checkpoint: None,
            finding: None,
        });
    }
    if let Some(transition) = carried {
        report_transition(step, &transition);
        session.transition = Some(transition);
    }
    // Ownership moves to this core as soon as the session is up.
    #[cfg(feature = "live-test-endpoints")]
    if super::session_open_save_fails() {
        return Ok(session);
    }
    let _ = persist(&mut session, false);
    Ok(session)
}

/// The member switch a boundary's own record names, for the same boundary sent again after a
/// refusal of B: what the first attempt replaced is still what this session replaces. The
/// member the first attempt was staged for is not carried (the target is the new request's).
fn moved_member(transition: &store::Transition) -> Option<hub::MemberMove> {
    if !transition.reasons.iter().any(|reason| reason == "member") {
        return None;
    }
    Some(hub::MemberMove {
        member: None,
        old_model: transition.old_model.clone()?,
        old_system_digest: transition.old_system_digest.clone()?,
    })
}

/// Completes a boundary whose session was reclaimed before it received its first request (its
/// record `unsent`, its old tree observed gone): a new session is started for this request's
/// target, on a new ID and a directory of its own, and takes the run over at the same boundary,
/// with the same checkpoint and projection. Nothing is summarized again and no evidence is
/// issued again; the request that follows carries the whole host conversation, as the first one
/// would have.
///
/// A failure before the session holds the run leaves the record as it was, so that the next
/// request completes the same boundary.
async fn start_unsent(
    step: &Step,
    catalog: Vec<super::protocol::CatalogTool>,
    catalog_digest: &str,
    system_digest: &str,
    run_dir: &store::RunDir,
    binding: Option<&store::Binding>,
    intent: intent::Intent,
) -> Result<Box<RunSession>, ProviderError> {
    let mismatch = |detail: &str| {
        unavailable(format!(
            "{} cannot complete its summary boundary: {detail}",
            step.run_id
        ))
    };
    let named = binding
        .and_then(|binding| binding.transition.as_ref())
        .filter(|transition| {
            transition.method == store::Method::HostSummary
                && transition.boundary_id == intent.boundary_id
        });
    let (checkpoint, reclaimed, replaced) = if let Some(transition) = named {
        (
            transition
                .checkpoint
                .clone()
                .unwrap_or_else(|| intent.key.checkpoint.clone()),
            Some(intent.old_session.clone().unwrap_or_default()),
            hub::Replaced {
                session_id: transition.replaced.clone(),
                catalog_digest: Some(transition.old_catalog_digest.clone()),
                event_bus: step.event_bus.clone(),
                member: moved_member(transition),
            },
        )
    } else {
        // The host committed the checkpoint and the record is still the stopped old session's:
        // it is the one replaced, and nothing was reclaimed.
        let old = binding
            .filter(|binding| {
                intent.old_session.as_deref() == Some(binding.session_id.as_str())
                    && intent.old_pending == binding.pending
            })
            .ok_or_else(|| mismatch("the run's session record does not name the boundary"))?;
        (
            intent.key.checkpoint.clone(),
            None,
            hub::Replaced {
                session_id: Some(old.session_id.clone()),
                catalog_digest: Some(old.catalog_digest.clone()),
                event_bus: step.event_bus.clone(),
                member: None,
            },
        )
    };
    let active = ActiveHome::Known(binding.and_then(|binding| binding.home.clone()));
    let launchable = preflight(step)?;
    let mut session = launch_session(
        step,
        launchable,
        catalog,
        catalog_digest,
        system_digest,
        Launch::Candidate(Stopped::NoLiveSession, None, active),
    )
    .await?;
    let key = intent.key.clone();
    let boundary_id = intent.boundary_id.clone();
    // The restart that brought the run to this request names the builds, the one that stopped the
    // run and the one that restored it; a record of this boundary made before that keeps its own.
    let restart = step.boundary.as_ref().and_then(|boundary| {
        boundary.facts().iter().find_map(|fact| match fact {
            BoundaryFact::Planned(fact) | BoundaryFact::Cold(fact) => Some(fact),
            _ => None,
        })
    });
    let provenance = hub::Provenance {
        reasons: named.map_or_else(
            || vec!["compaction".to_owned()],
            |transition| transition.reasons.clone(),
        ),
        old_build: restart
            .and_then(|fact| fact.old_build.clone())
            .or_else(|| named.and_then(|transition| transition.old_build.clone())),
        new_build: restart
            .and_then(|fact| fact.new_build.clone())
            .or_else(|| named.and_then(|transition| transition.new_build.clone())),
        old_catalog: named.and_then(|transition| transition.old_catalog.clone()),
        new_catalog: named.and_then(|transition| transition.new_catalog.clone()),
        finding: named.and_then(|transition| transition.finding.clone()),
    };
    hub::take_over(
        &mut session,
        &replaced,
        hub::Takeover {
            boundary_id: &boundary_id,
            checkpoint: &checkpoint,
            provenance: &provenance,
            key: Some(key),
            reclaimed: reclaimed.as_deref(),
        },
        Some(intent::IntentGuard::new(run_dir.clone(), intent, true)),
    )
    .map_err(unavailable)?;
    Ok(session)
}

/// Which directory under a run's `stage/` is the copy of the session that holds the run.
/// What is not known is never removed.
enum ActiveHome {
    Known(Option<String>),
    Unknown,
}

enum Launch<'a> {
    Fresh,
    /// The run's own session under its own ID. `current_system` hands the CLI this start's
    /// system prompt and tool catalog instead of the ones its transcript copy saved.
    Resume {
        id: &'a str,
        current_system: bool,
        /// The directory under the run's `stage/` the session's copy lives in, for a session that
        /// took the run over at a summary boundary.
        home: Option<&'a str>,
    },
    /// A new session on its own ID and private directory, next to the run's own copy and
    /// binding, which it leaves as they are (unlike `Fresh`, which starts from nothing).
    Candidate(
        Stopped,
        /// The scratch directory of the session being replaced, which the candidate must not take.
        Option<PathBuf>,
        /// The directory under `stage/` that holds the run now, as far as it is known.
        ActiveHome,
    ),
}

/// What stands between a candidate and its launch: the run's live session is confirmed gone
/// (the tree observed again after the kill), or there was none. A candidate is never
/// launched without one of these, so it never overlaps a session of its own run.
enum Stopped {
    NoLiveSession,
    /// The old session's tree is gone and its count (see [`ResidentPermit`]) goes to the
    /// candidate that takes its place: the run keeps its place, and a full table does not stop it.
    Confirmed(
        #[expect(dead_code, reason = "a witness: only its presence is required")] Retired,
        Option<ResidentPermit>,
    ),
}

/// What a launch needs from the host and the profile, checked before anything is created.
struct Launchable {
    host: hub::HostServices,
    bundle: BridgeBundle,
    target: LaunchTarget,
}

/// The authentication and destinations of one launch, checked but not yet used.
pub(super) enum LaunchTarget {
    Offline(LoopbackUpstream),
    Live(LiveProfile),
}

pub(super) fn launch_target(settings: &SdkSettings) -> Result<LaunchTarget, ProviderError> {
    match &settings.launch {
        SdkLaunch::Managed { .. } => Err(unavailable(
            "a managed profile is resolved to its account before it is launched",
        )),
        SdkLaunch::Offline { addr, ca } => LoopbackUpstream::new(*addr, ca.clone())
            .map(LaunchTarget::Offline)
            .map_err(|error| unavailable(error.to_string())),
        SdkLaunch::Live { store, expected } | SdkLaunch::LiveMeasured { store, expected } => {
            if !store.is_absolute() {
                return Err(unavailable(
                    "the credential store of a live launch must be an absolute path",
                ));
            }
            if expected.as_str() != settings.account_id {
                return Err(unavailable(
                    "the account a live launch is bound to is not the profile's account",
                ));
            }
            let mut profile = LiveProfile::new(store.clone(), expected.clone());
            if matches!(settings.launch, SdkLaunch::LiveMeasured { .. }) {
                profile = profile.stopping_on_refresh();
            }
            Ok(LaunchTarget::Live(super::redirect_for_tests(profile)))
        }
    }
}

fn preflight(step: &Step) -> Result<Launchable, ProviderError> {
    let host = hub::host_services().ok_or_else(|| {
        unavailable("the core has not installed its process ledger and session directory")
    })?;
    let bundle = open_pinned_bundle(&step.settings.bundle_dir)
        .map_err(|error| unavailable(format!("the bundle is refused: {error}")))?;
    let target = launch_target(&step.settings)?;
    Ok(Launchable {
        host,
        bundle,
        target,
    })
}

/// What is wrong on this host for a launch, found without sending anything: the first thing a
/// measurement checks, before it reserves an attempt. A word of a closed set, no text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalProblem {
    /// The core's process ledger and session directory are not installed.
    HostServices,
    /// A relay socket of the longest name a launch makes cannot be bound under the session
    /// directory (the path is over the limit of a unix socket, or not writable).
    RelaySocket,
    /// The process-guard bundle cannot be opened.
    GuardBundle,
    /// No bubblewrap executable was found.
    BwrapMissing,
    /// Bubblewrap cannot create the namespaces the inference boundary needs.
    BwrapProbe,
    /// macOS: `sandbox-exec` cannot apply a profile.
    SeatbeltProbe,
    /// The bundle is refused, or its Claude Code does not match its hash.
    Bundle,
}

impl LocalProblem {
    /// The word recorded for the problem.
    pub const fn word(self) -> &'static str {
        match self {
            Self::HostServices => "host_services",
            Self::RelaySocket => "relay_socket",
            Self::GuardBundle => "guard_bundle",
            Self::BwrapMissing => "bwrap_missing",
            Self::BwrapProbe => "bwrap_probe",
            Self::SeatbeltProbe => "seatbelt_probe",
            Self::Bundle => "bundle",
        }
    }
}

/// Binds a socket at the longest path a launch makes (a candidate's scratch directory, then
/// `relay/e.sock`) under `work_root`, and removes what it made.
fn relay_socket_fits(work_root: &std::path::Path) -> bool {
    let probe = work_root.join("x".repeat(hub::RUN_NAME_LEN + 1));
    let fits = create_private_dirs(&probe.join("relay")).is_ok()
        && std::os::unix::net::UnixListener::bind(probe.join("relay").join("e.sock")).is_ok();
    let _ = std::fs::remove_dir_all(&probe);
    fits
}

/// Checks the host side of a launch with `settings` and sends nothing: the session directory
/// holds a relay socket, the guard bundle opens, the boundary runs (bubblewrap on Linux, Seatbelt
/// on macOS), and the bundle's Claude Code
/// is the pinned file. Everything is local; no profile is read.
///
/// # Errors
/// The first [`LocalProblem`].
pub async fn local_preflight(settings: &SdkSettings) -> Result<(), LocalProblem> {
    let host = hub::host_services().ok_or(LocalProblem::HostServices)?;
    let work_root = host.work_root.clone();
    if !tokio::task::spawn_blocking(move || relay_socket_fits(&work_root))
        .await
        .unwrap_or(false)
    {
        return Err(LocalProblem::RelaySocket);
    }
    let ledger = host.ledger.clone();
    tokio::task::spawn_blocking(move || sandbox::inference::check_host(Some(&ledger)))
        .await
        .map_err(|_| LocalProblem::BwrapProbe)?
        .map_err(|problem| match problem {
            sandbox::inference::HostProblem::GuardBundle => LocalProblem::GuardBundle,
            sandbox::inference::HostProblem::BwrapMissing => LocalProblem::BwrapMissing,
            sandbox::inference::HostProblem::BwrapProbe => LocalProblem::BwrapProbe,
            sandbox::inference::HostProblem::SeatbeltProbe => LocalProblem::SeatbeltProbe,
        })?;
    let dir = settings.bundle_dir.clone();
    tokio::task::spawn_blocking(move || {
        let bundle = open_pinned_bundle(&dir).map_err(|_| LocalProblem::Bundle)?;
        bundle.verify_cli().map_err(|_| LocalProblem::Bundle)
    })
    .await
    .map_err(|_| LocalProblem::Bundle)?
}

/// Removes a candidate's directory if the launch fails before the session owns it.
struct DiscardUnlessStarted(Option<store::RunDir>);

impl DiscardUnlessStarted {
    fn started(&mut self) {
        self.0 = None;
    }
}

impl Drop for DiscardUnlessStarted {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take()
            && let Err(error) = dir.remove()
        {
            tracing::warn!(%error, "could not remove the directory of a candidate that did not start");
        }
    }
}

/// What a summary boundary is staged for: its identity, the conversation the old session holds
/// before the checkpoint (`before`) and the one the new session starts from (`after`).
struct Summary<'a> {
    boundary_id: &'a str,
    checkpoint: &'a str,
    /// The role-chain member the boundary moves the run to, for a compaction that a member
    /// switch required: the old session is then the one whose attempt was refused for certain
    /// (see [`refused_attempt_ground`]), never a live one.
    member: Option<&'a str>,
    before: &'a [&'a crate::Message],
    after: &'a [&'a crate::Message],
    /// The old session may wait on the results of its last tool batch (the batch is the last
    /// message the host holds, or is followed by its results).
    open_batch: bool,
    /// The calls of the tool wait a restarted run was sealed on: the record is then the stopped
    /// session's, with those calls unanswered and every result held by the host.
    seal: Option<&'a [String]>,
    /// The calls of the completed tool batch a restarted run stopped after: the record is then the
    /// stopped session's, with exactly those calls unanswered and every result held by the host.
    completed: Option<&'a [String]>,
    /// The record is a restart's: judged for a missing copy or another writer's version, which
    /// is what this boundary replaces.
    restart_copy: bool,
    /// The restart's own fact: what it proved about the tool catalog, which a summary of the
    /// restart may carry.
    restart: Option<&'a crate::sdk_boundary::RestartFact>,
    /// The record is judged for a differing tool catalog alone (see [`SummaryFacts`]), and the
    /// token of the record the restart fact's old build was read from.
    catalog_only: bool,
    evidence: Option<&'a str>,
    /// The boundary continues a run that had finished: the run holds no session, and the mark of
    /// the accepted input (`intent.json`) goes from pending to staged here.
    finished: Option<crate::sdk_boundary::FinishedFact>,
    /// The facts a refusal of an unconfirmed stop keeps for the run: the restart, the seal and the
    /// completed batch of this boundary (an unactivated restore is never one).
    held: Vec<BoundaryFact>,
    /// The kinds of the boundary's facts.
    provenance: hub::Provenance,
}

/// A run that the gate at the entry of a recovery does not let in is refused by name: logged, shown
/// as a diagnostic, and returned as the error of this entry. Nothing was started or sent.
fn gate_error(step: &Step, refusal: hub::GateRefusal) -> ProviderError {
    let detail = refusal.message(&step.run_id);
    tracing::warn!(run = %step.run_id, reason = refusal.word(), "a Claude Agent SDK recovery was refused at its entry");
    if let Some(bus) = step.event_bus.as_ref() {
        bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "providers.claude_agent_sdk".into(),
            severity: event_bus::DiagnosticSeverity::Warning,
            code: event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE.into(),
            detail: detail.clone(),
            run_id: Some(step.run_id.clone()),
            thread_id: None,
            call_id: None,
        }));
    }
    unavailable(detail)
}

/// A restart summary whose old session is not confirmed stopped is refused by name: logged, shown
/// as the stop diagnostic, and returned as the error of this entry. Nothing was started or sent,
/// and the run's records are kept. A refusal made while a record could not be read carries its own
/// tag, because Continue (ContinueChat) cannot lift it.
fn stop_error(step: &Step, refused: &stop::hold::Refused) -> ProviderError {
    let word = refused.refusal.cause().word();
    tracing::warn!(
        run = %step.run_id,
        cause = word,
        detail = refused.refusal.detail_for_log(),
        "a Claude Agent SDK restart summary was refused: the old session is not confirmed stopped"
    );
    if let Some(bus) = step.event_bus.as_ref() {
        bus.emit(event_bus::Event::new(
            refused.refusal.diagnostic(&step.run_id),
        ));
    }
    let said = format!(
        "{} cannot be recovered now: {} Nothing was started or sent, and the run's records are kept.",
        step.run_id, refused.refusal
    );
    if refused.unreadable {
        unavailable(format!(
            "{} {word}] {said} Continue (with an empty composer) cannot confirm this stop while the run's launch or session record cannot be read; once it can be read, the next attempt checks again.",
            stop::STOP_UNREADABLE_TAG
        ))
    } else {
        unavailable(format!(
            "{} {word}] {said} The old session's processes must be gone before this recovery can go on.",
            stop::STOP_UNCONFIRMED_TAG
        ))
    }
}

/// A candidate with no boundary goes on only if the run holds no mark of a finished run's
/// continuation (pending or staged): such a run is started by that boundary and no other way.
fn refuse_finished_mark(step: &Step) -> Result<(), ProviderError> {
    let Some(host) = hub::host_services() else {
        return Ok(());
    };
    intent::refuse_finished(&host.run_dir(&step.run_id))
        .map_err(|refusal| intent_error(step, &refusal))
}

/// A boundary record that stops a launch is a refusal of this run, shown to the user as a
/// diagnostic and never a reason for another run to wait.
fn intent_error(step: &Step, refusal: &intent::IntentRefusal) -> ProviderError {
    tracing::warn!(run = %step.run_id, %refusal, "a Claude Agent SDK boundary record stops this run");
    if let Some(bus) = step.event_bus.as_ref() {
        bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "providers.claude_agent_sdk".into(),
            severity: event_bus::DiagnosticSeverity::Warning,
            code: event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE.into(),
            detail: format!("{} cannot be launched: {refusal}", step.run_id),
            run_id: Some(step.run_id.clone()),
            thread_id: None,
            call_id: None,
        }));
    }
    unavailable(format!("{} cannot be launched: {refusal}", step.run_id))
}

/// The candidate of a stage: the live session of the run (if any) is retired first, and
/// only a confirmed retirement lets the candidate start.
///
/// A summary boundary records itself (see [`intent`]) before the live session is stopped. The
/// record is dropped again when the old session is confirmed gone and its copy is a completed
/// one (the run resumes it under its own ID), and otherwise stays until a boundary of the
/// same checkpoint, cut and projection takes the run over.
async fn stage(
    step: &Step,
    launchable: Launchable,
    reservation: Reservation,
    taken: Taken,
    summary: Option<Summary<'_>>,
    proc: &dyn ProcSource,
) -> Result<StagedCandidate, ProviderError> {
    let before = summary.as_ref().map(|summary| summary.before);
    let seal = summary.as_ref().and_then(|summary| summary.seal);
    let restart_copy = summary.as_ref().is_some_and(|summary| summary.restart_copy);
    let completed = summary.as_ref().and_then(|summary| summary.completed);
    let restart = summary.as_ref().and_then(|summary| summary.restart);
    let held_facts = summary
        .as_ref()
        .map_or(&[][..], |summary| summary.held.as_slice());
    let catalog_only = summary.as_ref().is_some_and(|summary| summary.catalog_only);
    let evidence = summary.as_ref().and_then(|summary| summary.evidence);
    let mut provenance = summary
        .as_ref()
        .map(|summary| summary.provenance.clone())
        .unwrap_or_else(|| hub::Provenance {
            reasons: vec!["compaction".to_owned()],
            ..hub::Provenance::default()
        });
    let key = summary
        .as_ref()
        .map(|summary| intent::IntentKey::of(summary.checkpoint, summary.before, summary.after));
    let catalog = convert::catalog_of(&step.tools);
    let catalog_digest = convert::catalog_digest(&step.tools);
    let system_digest = convert::digest(&[&step.system]);
    let mut replaced = hub::Replaced {
        session_id: None,
        catalog_digest: None,
        event_bus: step.event_bus.clone(),
        member: None,
    };
    let mut avoid = None;
    let mut guard: Option<intent::IntentGuard> = None;
    let mut restaged = false;
    let active;
    // A candidate with no boundary (`stage_candidate`) never goes on over the mark of a finished
    // run's continuation: it is looked at whether or not the run holds a session.
    let unmarked = summary.is_none();
    let stopped = match taken {
        Taken::Session(mut old) => {
            if unmarked && let Err(error) = refuse_finished_mark(step) {
                reservation.put(old);
                return Err(error);
            }
            if let Some(summary) = &summary
                && summary.finished.is_some()
            {
                // The run of a finished boundary holds no session: a live one is not that run's.
                reservation.put(old);
                return Err(unavailable(format!(
                    "{} has a live session, so the continuation of a finished run is not summarized; nothing was stopped",
                    step.run_id
                )));
            }
            if summary
                .as_ref()
                .is_some_and(|summary| summary.member.is_some())
            {
                // A live session moves to the next member in place or is refused at the
                // request; a summary follows only a refused attempt whose session is gone.
                reservation.put(old);
                return Err(unavailable(format!(
                    "{} has a live session, which a role-chain member switch does not replace; nothing was stopped",
                    step.run_id
                )));
            }
            if let Some(summary) = &summary
                && (summary.seal.is_some() || summary.completed.is_some() || summary.restart_copy)
            {
                // A restart's summary replaces the record of a session that is gone. A live
                // session of the run is not that record, and nothing is stopped for it.
                reservation.put(old);
                return Err(unavailable(format!(
                    "{} has a live session, so the restart is not summarized; nothing was stopped",
                    step.run_id
                )));
            }
            if let Some(summary) = &summary
                && let Err(error) = verify_live(
                    step,
                    &old,
                    summary.before,
                    &system_digest,
                    &catalog_digest,
                    summary.open_batch,
                )
            {
                // Nothing was stopped: the session goes back to its slot.
                reservation.put(old);
                return Err(error);
            }
            replaced.session_id = Some(old.identity.session_id.clone());
            replaced.catalog_digest = Some(old.identity.catalog_digest.clone());
            avoid = old.scratch_path().map(std::path::Path::to_path_buf);
            active = ActiveHome::Known(old.home_name());
            if let Some(summary) = &summary {
                // Before anything is stopped: what the kill will leave must be on disk first,
                // and a record that cannot be saved (or an earlier one that cannot be read)
                // refuses the stage while the session still runs.
                let run_dir = old.record_dir().clone();
                let recorded = run_dir.read_intent().and_then(|_| {
                    // A tree that cannot be taken whole (the bridge's process and the
                    // namespace init) would leave a record that proves nothing after the
                    // kill: the session is not stopped, and the next preparation looks again.
                    let tree = old.take_tree(proc)?;
                    let intent = intent::Intent::new(
                        &step.run_id,
                        summary.boundary_id,
                        intent::IntentKey::of(summary.checkpoint, summary.before, summary.after),
                        Some((
                            &old.identity.session_id,
                            &old.pending,
                            old.pending.is_empty() && old.sdk.is_some(),
                        )),
                        tree,
                        false,
                    );
                    run_dir.write_intent(&intent).map(|()| intent)
                });
                match recorded {
                    Ok(intent) => guard = Some(intent::IntentGuard::new(run_dir, intent, false)),
                    Err(refusal) => {
                        reservation.put(old);
                        return Err(intent_error(step, &refusal));
                    }
                }
            }
            let retired = match old.retire_for_boundary().await {
                Ok(retired) => retired,
                Err(error) => {
                    // The old session may still run: the record keeps what was seen of its
                    // tree, so that no launch of the run goes on before it is seen gone.
                    if let Some(guard) = guard.as_mut() {
                        guard.refresh_tree(old.tree_record());
                    }
                    return Err(unavailable(format!(
                        "{} has a session that could not be confirmed stopped, so no new session is started: {error}",
                        step.run_id
                    )));
                }
            };
            if let Some(guard) = guard.as_mut() {
                guard.old_tree_gone();
            }
            let permit = old.take_permit();
            Stopped::Confirmed(retired, permit)
        }
        Taken::Absent => {
            let run_dir = hub::host_services().map(|host| host.run_dir(&step.run_id));
            let record = run_dir.as_ref().map(RunDir::read);
            active = match &record {
                Some(Ok(record)) => {
                    ActiveHome::Known(record.as_ref().and_then(|binding| binding.home.clone()))
                }
                _ => ActiveHome::Unknown,
            };
            let mut held = None;
            if unmarked {
                refuse_finished_mark(step)?;
            }
            if let Some(summary) = summary
                .as_ref()
                .filter(|summary| summary.finished.is_some())
            {
                // The continuation of a finished run: the accepted input's pending mark is read,
                // the run's record is verified to hold nothing, and the stop of its last launch
                // is judged, all in the gate and the slot this stage holds. Only then does the mark
                // become the boundary's and the candidate start.
                let run_dir = run_dir.as_ref().ok_or_else(|| {
                    unavailable(
                        "the core has not installed its process ledger and session directory",
                    )
                })?;
                let before = before.unwrap_or_default();
                // The one redo of a started continuation goes on over the staged mark the host
                // verified its history against; every other stage over the pending one.
                let redo = summary.finished.and_then(|finished| finished.redo);
                let held_mark = match redo {
                    Some(evidence) => intent::owned_staged(run_dir, &step.run_id, evidence),
                    None => intent::owned_pending(run_dir, &step.run_id),
                }
                .map_err(|refusal| intent_error(step, &refusal))?;
                let (_, verified) = verify_record(
                    step,
                    before,
                    &system_digest,
                    &catalog_digest,
                    Replaces::FinishedRun,
                    None,
                    None,
                    None,
                )?;
                let judged = stop::judge(run_dir, &step.run_id, proc);
                if let stop::hold::Verdict::Refuse(refused) =
                    stop::hold::decide(run_dir, &step.run_id, judged, &[], verified)
                {
                    // The refusal's number is what a Continue that confirms it names. A redo
                    // leaves its mark as it is: the Continue is itself what asks for it.
                    if redo.is_none() {
                        let number = stop::hold::current_refusal(&step.run_id);
                        let refused_mark = held_mark.with_refusal(number);
                        if let Err(refusal) = run_dir.write_intent(&refused_mark) {
                            tracing::warn!(run = %step.run_id, %refusal, "the refusal number of a finished run's pending mark could not be saved");
                        }
                    }
                    return Err(stop_error(step, &refused));
                }
                let staged = key
                    .clone()
                    .and_then(|key| match redo {
                        Some(_) => held_mark.redo_staged(summary.boundary_id, key),
                        None => held_mark.finished_staged(summary.boundary_id, key),
                    })
                    .ok_or_else(|| {
                        unavailable("the boundary of a finished run names no projection")
                    })?;
                run_dir
                    .write_intent(&staged)
                    .map_err(|refusal| intent_error(step, &refusal))?;
                let guard = intent::IntentGuard::new(run_dir.clone(), staged, true);
                held = Some(match redo {
                    Some(_) => guard.reverting_to(held_mark),
                    None => guard,
                });
            }
            if let (Some(summary), Some(run_dir)) = (&summary, &run_dir)
                && summary.finished.is_none()
            {
                let binding = match &record {
                    Some(Ok(binding)) => binding.as_ref(),
                    _ => None,
                };
                let purpose = intent::Purpose::Restage {
                    checkpoint: summary.checkpoint,
                    before: summary.before,
                    after: summary.after,
                };
                match intent::settle(run_dir, &step.run_id, binding, proc, &purpose) {
                    Err(refusal) => return Err(intent_error(step, &refusal)),
                    Ok(intent::Settled::Held(mut intent)) => {
                        if seal.is_some() || completed.is_some() || restart_copy {
                            // The record of an unfinished boundary of this run is not the
                            // evidence of a restart's summary, and is left as it is.
                            return Err(intent_error(
                                step,
                                &intent::IntentRefusal::Mismatch {
                                    held: intent.key.checkpoint.clone(),
                                    detail: "the run holds an unfinished boundary, which a restart's summary does not complete"
                                        .to_owned(),
                                },
                            ));
                        }
                        // The completion of the boundary that was held is launched only under the
                        // owner and the identity the stopped session had: before the record is
                        // touched or anything is started.
                        verify_stopped_record(
                            step,
                            binding,
                            &intent,
                            &system_digest,
                            &catalog_digest,
                        )?;
                        restaged = true;
                        // The same checkpoint, cut and projection, under the identity of this
                        // request.
                        intent.boundary_id = summary.boundary_id.to_owned();
                        run_dir
                            .write_intent(&intent)
                            .map_err(|refusal| intent_error(step, &refusal))?;
                        replaced.session_id = intent.old_session.clone();
                        replaced.catalog_digest =
                            binding.map(|binding| binding.catalog_digest.clone());
                        held = Some(intent::IntentGuard::new(run_dir.clone(), *intent, true));
                    }
                    Ok(intent::Settled::Committed(committed)) => {
                        // Only a request is settled to a committed boundary; a restage never is.
                        return Err(intent_error(
                            step,
                            &intent::IntentRefusal::Mismatch {
                                held: committed.key.checkpoint.clone(),
                                detail: "a boundary already committed by the host cannot be staged again"
                                    .to_owned(),
                            },
                        ));
                    }
                    Ok(intent::Settled::Clear | intent::Settled::Dropped) => {}
                }
            }
            if held.is_none()
                && let Some(before) = before
            {
                if let Some(member) = summary.as_ref().and_then(|summary| summary.member) {
                    let binding = refused_attempt_ground(step, before, &system_digest, &catalog_digest)
                        .map_err(|why| {
                            unavailable(format!(
                                "{} cannot take a summary boundary for a member switch: {why}; nothing was stopped",
                                step.run_id
                            ))
                        })?;
                    replaced.session_id = Some(binding.session_id);
                    replaced.catalog_digest = Some(binding.catalog_digest);
                    replaced.member = Some(hub::MemberMove {
                        member: Some(member.to_owned()),
                        old_model: binding.model,
                        old_system_digest: binding.system_digest,
                    });
                } else {
                    // A stage that carries the facts of a refusal this core still holds is a
                    // retry of it.
                    let retry = restart.and_then(|_| {
                        stop::hold::held_retry(&step.run_id, held_facts, catalog_only)
                    });
                    let ((id, digest, finding, sealed_catalog, sent_build), verified) =
                        verify_record(
                            step,
                            before,
                            &system_digest,
                            &catalog_digest,
                            Replaces::of(seal, completed, restart_copy, catalog_only),
                            restart,
                            evidence,
                            retry,
                        )?;
                    if let Some((_, held_digest)) = retry
                        && verified != Some(held_digest)
                    {
                        // The facts were verified against another binding than this one, even if
                        // this one passes: they are not carried over it.
                        return Err(refused(
                            step,
                            store::stale_record(
                                &step.run_id,
                                "the session record is not the one the refused recovery verified",
                            ),
                        ));
                    }
                    // Without a restart activation a completed batch is replaced only beside an
                    // unchanged catalog. Refused before the stop is judged, so that this
                    // combination keeps no hold.
                    if catalog_only
                        && completed.is_some()
                        && digest.as_deref() != Some(catalog_digest.as_str())
                    {
                        return Err(unavailable(format!(
                            "{}: without a restart activation a completed tool batch is summarized only when the saved session was started with the tool catalog sent now; nothing was sent",
                            step.run_id
                        )));
                    }
                    if let (Some(_), Some(run_dir)) = (restart, &run_dir) {
                        // The one place a restart summary is judged for its old session's stop:
                        // after the gate, `settle` and the record's verification, before anything
                        // is launched.
                        let judged = stop::judge(run_dir, &step.run_id, proc);
                        if let stop::hold::Verdict::Refuse(refused) =
                            stop::hold::decide(run_dir, &step.run_id, judged, held_facts, verified)
                        {
                            return Err(stop_error(step, &refused));
                        }
                    }
                    replaced.session_id = id;
                    replaced.catalog_digest = digest;
                    if let Some(finding) = &finding {
                        // The stop point a completed batch was found at is already recorded.
                        if provenance.finding.is_none() {
                            provenance.finding = Some(describe_finding(finding));
                        }
                    }
                    if finding.is_some() || sealed_catalog {
                        let saved = replaced.catalog_digest.as_deref().unwrap_or_default();
                        if saved != catalog_digest {
                            if let Some(proven) = proven_catalogs(restart, saved, &catalog_digest) {
                                provenance.old_catalog.clone_from(&proven.old_catalog);
                                provenance.new_catalog.clone_from(&proven.new_catalog);
                            } else {
                                provenance.finding = beside_unproven_catalog(
                                    provenance.finding.take(),
                                    finding.as_ref(),
                                );
                            }
                        }
                    }
                    if catalog_only {
                        provenance.old_build = sent_build;
                    }
                }
            }
            guard = held;
            Stopped::NoLiveSession
        }
    };
    let session = launch_session(
        step,
        launchable,
        catalog,
        &catalog_digest,
        &system_digest,
        Launch::Candidate(stopped, avoid, active),
    )
    .await?;
    Ok(StagedCandidate::new(
        session,
        reservation,
        replaced,
        guard,
        key,
        provenance,
        restaged,
    ))
}

/// The boundary of a stopped session is completed only by a launch that the stopped session's
/// owner could have made, under the account and settings it was started with: a record another
/// core owns, another run's or another identity's is never restaged over.
fn verify_stopped_record(
    step: &Step,
    binding: Option<&store::Binding>,
    intent: &intent::Intent,
    system_digest: &str,
    catalog_digest: &str,
) -> Result<(), ProviderError> {
    let mismatch = |detail: String| {
        intent_error(
            step,
            &intent::IntentRefusal::Mismatch {
                held: intent.key.checkpoint.clone(),
                detail,
            },
        )
    };
    let Some(binding) = binding else {
        return Err(mismatch("the run's session record is gone".to_owned()));
    };
    let alive = |pid: u32| super::alive::process_exists(pid);
    if let Err(refusal) = binding.check_ownership(&step.run_id, std::process::id(), &alive) {
        return Err(unavailable(format!(
            "{} cannot complete the boundary of its stopped session: {}; nothing was started",
            step.run_id, refusal.reason
        )));
    }
    let differences = intent::identity_differences(
        binding,
        intent,
        &intent::StoppedIdentity {
            run_id: &step.run_id,
            profile: &step.settings.profile,
            account: &step.settings.account_id,
            model: &step.model,
            system_digest,
            catalog_digest,
            max_output_tokens: step.generation.max_output_tokens,
            effort: step.generation.effort.as_deref(),
        },
    );
    if differences.is_empty() {
        return Ok(());
    }
    Err(mismatch(format!(
        "the restage is not under the run, account and settings the stopped session was started with: {}",
        differences.join(", ")
    )))
}

/// A live session may be replaced at a summary boundary only if it holds exactly the host
/// conversation before the checkpoint (a prefix of it) with no call waiting for a result,
/// under the very instructions, catalog and settings the next request carries.
fn verify_live(
    step: &Step,
    old: &RunSession,
    before: &[&crate::Message],
    system_digest: &str,
    catalog_digest: &str,
    open_batch: bool,
) -> Result<(), ProviderError> {
    let refuse = |detail: &str| {
        Err(unavailable(format!(
            "{} cannot take a summary boundary: {detail}; nothing was stopped",
            step.run_id
        )))
    };
    if !old.pending.is_empty() && !(open_batch && ends_in_batch(old, before)) {
        return refuse("the session still waits for the results of tool calls");
    }
    if old.identity.profile != step.settings.profile
        || old.identity.account != step.settings.account_id
        || old.identity.model != step.model
        || old.identity.system_digest != system_digest
        || old.identity.catalog_digest != catalog_digest
        || old.identity.generation != step.generation
    {
        return refuse(
            "the profile, model, instructions, tool catalog, output limit or reasoning effort differ from the session's",
        );
    }
    let held = old.history.len();
    if before.len() < held {
        return refuse("the host history is shorter than what the session holds");
    }
    let same = before[..held]
        .iter()
        .zip(old.history.iter().zip(&old.contents))
        .all(|(message, (shape, content))| {
            convert::shape(message) == *shape && convert::content_digest(message) == *content
        });
    if !same {
        return refuse("the host history no longer matches what the session holds");
    }
    Ok(())
}

/// The calls the session waits on are, in order, the tool calls of the last message it holds:
/// the assistant step the host has in `before` at that position.
fn ends_in_batch(old: &RunSession, before: &[&crate::Message]) -> bool {
    let held = old.history.len();
    let Some(last) = held.checked_sub(1).and_then(|index| before.get(index)) else {
        return false;
    };
    let calls: Vec<&str> = last
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    last.role == Role::Assistant
        && calls.len() == old.pending.len()
        && calls.iter().zip(&old.pending).all(|(call, id)| call == id)
}

/// What a summary boundary replaces when the run has no live session: the record the host
/// judges, and the one case of it that the boundary stands in for.
#[derive(Clone, Copy)]
enum Replaces<'a> {
    /// A record that could be resumed as it stands (a compaction).
    Resumable,
    /// The stopped session of a sealed tool wait, with these calls.
    SealedWait(&'a [String]),
    /// The stopped session of a tool batch that finished on the host, with these calls.
    CompletedBatch(&'a [String]),
    /// A restart's record whose transcript copy is missing, cannot be trusted or was written by
    /// another version.
    UnreadableCopy,
    /// The record of a run restored without an activation, whose session was started with
    /// another tool catalog than the request's and which differs in nothing else.
    ChangedCatalog,
    /// A run that had finished and holds no session record: there is nothing to replace, and a
    /// record that is there is not the run's to summarize over.
    FinishedRun,
}

impl<'a> Replaces<'a> {
    fn of(
        seal: Option<&'a [String]>,
        completed: Option<&'a [String]>,
        restart_copy: bool,
        catalog_only: bool,
    ) -> Self {
        match (seal, completed, restart_copy, catalog_only) {
            (Some(calls), ..) => Self::SealedWait(calls),
            (None, Some(calls), ..) => Self::CompletedBatch(calls),
            (None, None, _, true) => Self::ChangedCatalog,
            (None, None, true, false) => Self::UnreadableCopy,
            (None, None, false, false) => Self::Resumable,
        }
    }
}

/// What a boundary's finding says when the tool catalog differs and nothing proves it: the
/// finding of the restart followed by `+catalog_changed`, or `catalog_changed` alone. A finding
/// that already is the catalog's is not repeated.
fn beside_unproven_catalog(
    recorded: Option<String>,
    found: Option<&crate::sdk_boundary::Finding>,
) -> Option<String> {
    if found == Some(&crate::sdk_boundary::Finding::CatalogChanged) {
        return recorded;
    }
    Some(match recorded {
        Some(base) => format!("{base}+catalog_changed"),
        None => "catalog_changed".to_owned(),
    })
}

/// The build that sent the saved session its catalog, as the restored run's own catalog
/// evidence names it: only for the very record that evidence was derived from.
fn sent_build_of(
    fact: Option<&crate::sdk_boundary::RestartFact>,
    evidence: Option<&str>,
    binding: &store::Binding,
) -> Option<String> {
    let build = fact?
        .old_build
        .as_deref()
        .filter(|build| !build.trim().is_empty())?;
    (evidence? == binding.token()).then(|| build.to_owned())
}

fn describe_finding(finding: &crate::sdk_boundary::Finding) -> String {
    use crate::sdk_boundary::Finding;
    match finding {
        Finding::CopyMissing => "copy_missing".to_owned(),
        Finding::CompletedBatch => "completed_batch".to_owned(),
        Finding::CatalogChanged => "catalog_changed".to_owned(),
        Finding::CopyDiverged(fault) => format!("copy_{}", fault.as_str()),
        Finding::VersionDifference(fields) => format!(
            "version_difference:{}",
            fields
                .iter()
                .map(|field| field.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

/// The session id, the catalog digest and the finding a restart summary replaces, as verified,
/// whether a differing catalog came with a sealed wait, and the build that sent the record's
/// catalog when the run's own evidence names it for this very record (see [`sent_build_of`]).
type Verified = (
    Option<String>,
    Option<String>,
    Option<crate::sdk_boundary::Finding>,
    bool,
    Option<String>,
);

/// With no live session, the run's record has to be one that could be resumed against `before`:
/// the same judgement as a resume, so that a run nobody has proven the history of is not
/// summarized. Returns the session and catalog digest the record names, and what a restart's
/// summary replaced it for. A run with neither a record nor history has nothing to replace.
///
/// With a sealed wait the record is instead the one judgement that says: the stopped session's
/// calls are unanswered in the SDK, they are those of the wait, and the host holds every result
/// of that batch in order. With an unreadable copy it is the judgement that says the copy is
/// truly absent, was written by another SDK, Claude Code or Node, or cannot be trusted for one
/// of the reasons [`restart_copy_finding`] names, and nothing else differs.
/// Anything else the judgement found (another catalog, profile, account or setting, an altered
/// or unreadable copy) is a refusal with it. A changed catalog alone is replaced only when the
/// record names it as a well-formed digest, and only with a record to compare: a run with no
/// record at all is never summarized for it.
#[allow(clippy::too_many_arguments)]
fn verify_record(
    step: &Step,
    before: &[&crate::Message],
    system_digest: &str,
    catalog_digest: &str,
    replaces: Replaces<'_>,
    restart: Option<&crate::sdk_boundary::RestartFact>,
    evidence: Option<&str>,
    retry: Option<(u64, [u8; 32])>,
) -> Result<(Verified, Option<[u8; 32]>), ProviderError> {
    let host = hub::host_services().ok_or_else(|| {
        unavailable("the core has not installed its process ledger and session directory")
    })?;
    let run_dir = host.run_dir(&step.run_id);
    let (seen, record) = run_dir.read_verified();
    // A retry of a refusal read the binding: one that is not the binding that refusal's facts were
    // verified against voids its number, before anything below can return early.
    if let Some((number, _)) = retry {
        stop::hold::check_verified(&step.run_id, number, &seen);
    }
    let verified = match seen {
        store::Seen::Bytes(digest) => Some(digest),
        store::Seen::Absent | store::Seen::Unreadable => None,
    };
    let record = record.map_err(|refusal| refused(step, refusal))?;
    if matches!(replaces, Replaces::FinishedRun) {
        // The run's session ended with it: the continuation is staged only over no record.
        return match record {
            None => Ok(((None, None, None, false, None), verified)),
            Some(_) => Err(refused(
                step,
                store::stale_record(
                    &step.run_id,
                    "the finished run holds a session record, which a continuation does not replace",
                ),
            )),
        };
    }
    let Some(binding) = record else {
        let has_history = before
            .iter()
            .any(|message| message.role != Role::User || has_tool_result(message));
        if has_history || matches!(replaces, Replaces::ChangedCatalog) {
            return Err(refused(step, store::missing_record(&step.run_id)));
        }
        return Ok(((None, None, None, false, None), verified));
    };
    let seal = match replaces {
        Replaces::SealedWait(calls) => Some(calls),
        Replaces::Resumable
        | Replaces::UnreadableCopy
        | Replaces::CompletedBatch(_)
        | Replaces::ChangedCatalog
        | Replaces::FinishedRun => None,
    };
    let judged = judge_with_seal(
        step,
        &binding,
        &run_dir.home_of(&binding),
        before,
        system_digest,
        catalog_digest,
        seal,
        None,
    )?;
    let mut finding = None;
    let mut sealed_catalog = false;
    let pending: &[String] = match (replaces, judged) {
        (Replaces::Resumable, judged) => {
            judged.map_err(|refusal| refused(step, refusal))?;
            &[]
        }
        (Replaces::UnreadableCopy, Err(refusal)) => {
            finding = Some(
                restart_copy_finding(&refusal, &binding, before, restart, catalog_digest, true)
                    .ok_or_else(|| refused(step, refusal))?,
            );
            &[]
        }
        (Replaces::ChangedCatalog, Err(refusal)) => {
            let proven =
                proven_catalogs(restart, &binding.catalog_digest, catalog_digest).is_some();
            let known = proven || convert::is_catalog_digest(&binding.catalog_digest);
            finding = Some(
                refusal
                    .catalog_finding(known)
                    .ok_or_else(|| refused(step, refusal))?,
            );
            &[]
        }
        (Replaces::ChangedCatalog, Ok(_)) => {
            return Err(unavailable(format!(
                "{} holds a record that resumes as it stands, so a summary for a changed tool catalog has nothing to replace",
                step.run_id
            )));
        }
        (Replaces::UnreadableCopy, Ok(_)) => {
            return Err(unavailable(format!(
                "{} holds a record that resumes as it stands, so a restart's summary has nothing to replace",
                step.run_id
            )));
        }
        (Replaces::CompletedBatch(calls), Err(refusal)) => {
            let proven =
                proven_catalogs(restart, &binding.catalog_digest, catalog_digest).is_some();
            let known = proven || convert::is_catalog_digest(&binding.catalog_digest);
            finding = Some(
                refusal
                    .completed_batch_finding(&binding.pending, calls, known)
                    .ok_or_else(|| refused(step, refusal))?,
            );
            sealed_catalog = binding.catalog_digest != catalog_digest;
            &binding.pending
        }
        (Replaces::CompletedBatch(_), Ok(_)) => {
            return Err(unavailable(format!(
                "{} holds a record that resumes as it stands, so a restart's summary of a completed tool batch has nothing to replace",
                step.run_id
            )));
        }
        (Replaces::SealedWait(_), Err(refusal)) => {
            let proven =
                proven_catalogs(restart, &binding.catalog_digest, catalog_digest).is_some();
            let known = proven || convert::is_catalog_digest(&binding.catalog_digest);
            if !refusal.is_confirmed_sealed_wait(known) {
                return Err(refused(step, refusal));
            }
            sealed_catalog = binding.catalog_digest != catalog_digest;
            &binding.pending
        }
        (Replaces::SealedWait(_), Ok(_)) => {
            return Err(unavailable(format!(
                "{} holds no sealed tool wait in its session record, so a restart's summary has nothing to replace",
                step.run_id
            )));
        }
        (Replaces::FinishedRun, _) => {
            return Err(unavailable(format!(
                "{} holds a session record, which the continuation of a finished run does not replace",
                step.run_id
            )));
        }
    };
    let shapes: Vec<String> = before.iter().map(|m| convert::shape(m)).collect();
    convert::plan(
        before,
        &shapes[..binding.host.messages.min(shapes.len())],
        pending,
    )
    .map_err(|error| refused(step, store::stale_record(&step.run_id, &error.to_string())))?;
    let sent_build = sent_build_of(restart, evidence, &binding);
    Ok((
        (
            Some(binding.session_id),
            Some(binding.catalog_digest),
            finding,
            sealed_catalog,
            sent_build,
        ),
        verified,
    ))
}

/// What a restarted run's saved record is, for the host to decide before anything is staged:
/// `Some` only for the findings a restart's summary replaces (the copy is truly missing or cannot
/// be trusted, another SDK, Claude Code or Node wrote it, or, when the host names the calls of the
/// tool batch it stopped after (`completed`), that batch never reached the session; `copy_entry`
/// is whether the boundary is a lone planned or cold restart). Every other judgement,
/// resumable or refused, is `None` and is delivered by the request itself as before.
#[allow(clippy::too_many_arguments)]
fn restart_finding(
    step: &Step,
    before: &[&crate::Message],
    system_digest: &str,
    catalog_digest: &str,
    restart: Option<&crate::sdk_boundary::RestartFact>,
    completed: Option<&[String]>,
    unactivated: bool,
    copy_entry: bool,
) -> Result<Option<crate::sdk_boundary::Finding>, ProviderError> {
    let host = hub::host_services().ok_or_else(|| {
        unavailable("the core has not installed its process ledger and session directory")
    })?;
    let run_dir = host.run_dir(&step.run_id);
    // A record that cannot be read is judged by the request that needs it, never summarized.
    let Ok(Some(binding)) = run_dir.read() else {
        return Ok(None);
    };
    if unactivated {
        let same_catalog = binding.catalog_digest == catalog_digest;
        match completed {
            // A run restored without an activation whose record names the catalog the request
            // sends has nothing to ask about: neither the bundle nor the transcript copy is read.
            None if same_catalog => return Ok(None),
            // Its completed batch is replaced only beside that same catalog.
            Some(_) if !same_catalog => return Ok(None),
            _ => {}
        }
    }
    let judged = judge_with_seal(
        step,
        &binding,
        &run_dir.home_of(&binding),
        before,
        system_digest,
        catalog_digest,
        None,
        None,
    )?;
    let known = proven_catalogs(restart, &binding.catalog_digest, catalog_digest).is_some()
        || convert::is_catalog_digest(&binding.catalog_digest);
    Ok(judged.err().and_then(|refusal| match completed {
        Some(calls) => refusal.completed_batch_finding(&binding.pending, calls, known),
        None if unactivated => refusal.catalog_finding(known),
        None => restart_copy_finding(
            &refusal,
            &binding,
            before,
            restart,
            catalog_digest,
            copy_entry,
        ),
    }))
}

/// The finding a restart's summary replaces a refused record for, the one rule the restart's
/// query ([`restart_finding`]) and the stage ([`verify_record`]) both apply: the copy is truly
/// absent, another SDK, Claude Code or Node wrote it, or only the tool catalog differs (each as
/// before), or, when `copy_entry` says this is a restart's own summary (a lone planned or cold
/// restart for the query, the restart's copy for the stage), only the transcript copy cannot be
/// trusted. That last finding also needs a record with nothing unfinished, a confirmed position
/// of the form a copy is written from, and exactly one unsent user input after it.
fn restart_copy_finding(
    refusal: &store::Refusal,
    binding: &store::Binding,
    before: &[&crate::Message],
    restart: Option<&crate::sdk_boundary::RestartFact>,
    current_catalog: &str,
    copy_entry: bool,
) -> Option<crate::sdk_boundary::Finding> {
    let proven = proven_catalogs(restart, &binding.catalog_digest, current_catalog).is_some();
    let known = proven || convert::is_catalog_digest(&binding.catalog_digest);
    refusal
        .restart_finding(known)
        .or_else(|| {
            if proven {
                None
            } else {
                refusal.catalog_finding(known)
            }
        })
        .or_else(|| {
            (copy_entry
                && binding.holds_nothing_unfinished()
                && binding.sdk_position_well_formed()
                && one_unsent_input(before, binding.host.messages))
            .then(|| refusal.copy_finding(convert::is_catalog_digest(&binding.catalog_digest)))
            .flatten()
        })
}

/// Whether the host history holds exactly one message after the `held` ones the record confirmed,
/// and it is user input the conversion carries: a summary of one unsent input loses nothing,
/// because the one input is the one the summary keeps. `held` is read from disk, so it is never
/// added to or used as a bare index.
fn one_unsent_input(before: &[&crate::Message], held: usize) -> bool {
    if !matches!(before.get(held..), Some([message]) if message.role == Role::User) {
        return false;
    }
    let shapes: Vec<String> = before[..held].iter().map(|m| convert::shape(m)).collect();
    convert::plan(before, &shapes, &[]).is_ok()
}

/// The restart's consumed evidence, when it proves why the tool catalog differs: the record's
/// catalog is the one the old build last sent and the request's is the one the new build sends.
fn proven_catalogs<'a>(
    restart: Option<&'a crate::sdk_boundary::RestartFact>,
    saved: &str,
    current: &str,
) -> Option<&'a crate::sdk_boundary::RestartFact> {
    let fact = restart?;
    let (old, new) = fact.effective_catalogs()?;
    (saved == old && current == new).then_some(fact)
}

/// Judges a run's record against the host conversation and the build now serving it.
/// `restored` is the change of catalog a run restored without an activation proves, once the SDK
/// client has held it against the very record judged ([`restored_change`]).
fn judge_record(
    step: &Step,
    binding: &store::Binding,
    home: &store::RunDir,
    conversation: &[&crate::Message],
    system_digest: &str,
    catalog_digest: &str,
    restored: Option<&crate::sdk_boundary::RestartFact>,
) -> Result<store::Resume, ProviderError> {
    judge_with_seal(
        step,
        binding,
        home,
        conversation,
        system_digest,
        catalog_digest,
        None,
        restored,
    )?
    .map_err(|refusal| refused(step, refusal))
}

/// The change of catalog the boundary of a run restored without an activation proves for
/// `binding`: its restored fact, when the token it names is the token of this very record and the
/// old catalog it names is the one the record's session was sent. Anything else proves nothing.
fn restored_change<'a>(
    step: &'a Step,
    binding: &store::Binding,
) -> Option<&'a crate::sdk_boundary::RestartFact> {
    let restored = step
        .boundary
        .as_ref()
        .and_then(ClaimedBoundary::restored_tool_change)?;
    binding.restored_change(restored)
}

/// The judgement itself, with its refusal left to the caller. `seal` is the sealed wait a
/// restart's summary names; without it the request's own boundary says whether there is one.
#[allow(clippy::too_many_arguments)]
fn judge_with_seal(
    step: &Step,
    binding: &store::Binding,
    home: &store::RunDir,
    conversation: &[&crate::Message],
    system_digest: &str,
    catalog_digest: &str,
    seal: Option<&[String]>,
    restored: Option<&crate::sdk_boundary::RestartFact>,
) -> Result<Result<store::Resume, store::Refusal>, ProviderError> {
    judge_with(
        step,
        binding,
        conversation,
        system_digest,
        catalog_digest,
        seal,
        restored,
        boundary_member(step).is_some(),
        None,
        || store::read_transcript(&home.config_dir(), &binding.session_id),
    )
}

/// [`judge_with_seal`] with the member switch, the owner the record is judged under and the
/// transcript the judgement reads given by the caller. `owner` is the profile and account a
/// request for another profile is judged as (see [`judged_owner`]); `None` judges the request's
/// own, as every ordinary resume does.
#[allow(clippy::too_many_arguments)]
fn judge_with(
    step: &Step,
    binding: &store::Binding,
    conversation: &[&crate::Message],
    system_digest: &str,
    catalog_digest: &str,
    seal: Option<&[String]>,
    restored: Option<&crate::sdk_boundary::RestartFact>,
    member_switch: bool,
    owner: Option<(&str, &str)>,
    transcript: impl FnOnce() -> store::Transcript,
) -> Result<Result<store::Resume, store::Refusal>, ProviderError> {
    let bundle = open_pinned_bundle(&step.settings.bundle_dir)
        .map_err(|error| unavailable(format!("the bundle is refused: {error}")))?;
    let versions = store::Versions::of(&bundle);
    let alive = |pid: u32| super::alive::process_exists(pid);
    let now = store::Current {
        run_id: &step.run_id,
        profile: owner.map_or(step.settings.profile.as_str(), |(profile, _)| profile),
        account: owner.map_or(step.settings.account_id.as_str(), |(_, account)| account),
        versions: &versions,
        model: &step.model,
        system_digest,
        catalog_digest,
        max_output_tokens: step.generation.max_output_tokens,
        effort: step.generation.effort.as_deref(),
        own_pid: std::process::id(),
        holder_alive: &alive,
    };
    let seal: Option<Vec<String>> = seal.map(<[String]>::to_vec).or_else(|| {
        step.boundary.as_ref().and_then(|boundary| {
            boundary.facts().iter().find_map(|fact| match fact {
                crate::sdk_boundary::BoundaryFact::Seal { calls } => Some(calls.clone()),
                _ => None,
            })
        })
    });
    let restart_tool_change = step
        .boundary
        .as_ref()
        .and_then(ClaimedBoundary::restart_tool_change);
    let evidence = store::Evidence {
        conversation,
        seal: seal.as_deref(),
        catalog_change: restart_tool_change
            .or(restored)
            .and_then(|change| change.effective_catalogs())
            .map(|(old, new)| store::CatalogChange { old, new }),
        member_switch,
    };
    Ok(binding.judge(&now, &evidence, transcript))
}

async fn start_session(
    step: &Step,
    catalog: Vec<super::protocol::CatalogTool>,
    catalog_digest: &str,
    system_digest: &str,
    launch: Launch<'_>,
) -> Result<Box<RunSession>, ProviderError> {
    hub::begin_launch(&step.run_id);
    let launchable = preflight(step).inspect_err(|_| {
        hub::note_launch_failure(&step.run_id, hub::LaunchFailure::Preflight);
    })?;
    launch_session(
        step,
        launchable,
        catalog,
        catalog_digest,
        system_digest,
        launch,
    )
    .await
}

async fn launch_session(
    step: &Step,
    launchable: Launchable,
    catalog: Vec<super::protocol::CatalogTool>,
    catalog_digest: &str,
    system_digest: &str,
    mut launch: Launch<'_>,
) -> Result<Box<RunSession>, ProviderError> {
    // Before anything of the launch is created or removed: a full table refuses a new tree here,
    // and a candidate that replaces a tree just confirmed gone arrives with that tree's count.
    let stopped = match &mut launch {
        Launch::Candidate(Stopped::Confirmed(_, permit), ..) => permit.take(),
        _ => None,
    };
    let granted = step
        .place
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let kept = hub::take_handed(&step.run_id);
    // One place per launch, in this order: the one of the tree just stopped, the one the request
    // waited for, the one the run kept across a member switch. A place that is not used is given
    // back here, outside every hub lock, so that a run never holds two.
    let mut offered = [stopped, granted, kept].into_iter().flatten();
    let handed = offered.next();
    drop(offered);
    let permit = match handed {
        Some(permit) => permit,
        None => ResidentPermit::admit().map_err(|full| {
            hub::note_launch_failure(&step.run_id, hub::LaunchFailure::ResidentLimit);
            unavailable(format!(
                "{} cannot start a new session: {full}. Nothing was started and no running session was stopped. \
                 To continue, finish or cancel another SDK run so that its session is released, then start this run (or send this request) again; \
                 or raise `max_resident_sessions` in the `backend` of the agent-sdk profile(s) (one limit for the whole core, default {}) and reload the settings",
                step.run_id,
                config::DEFAULT_MAX_RESIDENT_SESSIONS,
            ))
        })?,
    };
    let Launchable {
        host,
        bundle,
        target,
    } = launchable;
    let own_dir = host.run_dir(&step.run_id);
    let mut run_dir = own_dir.clone();
    let mut scratch = host.scratch_dir(&step.run_id);
    let mut discard = DiscardUnlessStarted(None);
    let local = |detail: String| {
        hub::note_launch_failure(&step.run_id, hub::LaunchFailure::LocalSetup);
        unavailable(detail)
    };
    let (session_id, resume) = match launch {
        Launch::Fresh => {
            // A new session starts from nothing: whatever an earlier attempt left is not
            // a position the host agreed to.
            run_dir.remove().map_err(|error| {
                local(format!(
                    "the previous session copy cannot be removed: {error}"
                ))
            })?;
            (uuid::Uuid::new_v4().to_string(), false)
        }
        Launch::Resume { id, home, .. } => {
            if let Some(home) = home {
                run_dir = own_dir.candidate(home);
            }
            (id.to_owned(), true)
        }
        Launch::Candidate(_, ref avoid, ref active) => {
            // What an earlier stage of this run left behind (a crash before it could be
            // collected) belongs to no live candidate: this run's slot is ours.
            if let ActiveHome::Known(active) = active {
                clear_stage_root(&own_dir, active.as_deref()).map_err(|error| {
                    local(format!(
                        "an earlier candidate's directory cannot be removed: {error}"
                    ))
                })?;
            }
            let id = uuid::Uuid::new_v4().to_string();
            run_dir = own_dir.candidate(&id);
            scratch = host.candidate_scratch_dir(&step.run_id, avoid.as_deref());
            discard = DiscardUnlessStarted(Some(run_dir.clone()));
            (id, false)
        }
    };
    if let Some(parent) = run_dir.0.parent() {
        create_private_dirs(parent)
            .map_err(|error| local(format!("the session directory cannot be created: {error}")))?;
    }
    create_session_dir(&host.work_root, &scratch)
        .map_err(|error| local(format!("the session directory cannot be created: {error}")))?;
    create_private_dirs(&run_dir.0)
        .map_err(|error| local(format!("the session directory cannot be created: {error}")))?;
    let work = WorkDir(scratch.clone());
    let versions = store::Versions::of(&bundle);
    // What a launch spawned is read off the core's ledger, which registers every child: a
    // launch that spawned nothing is one whose end needs no process confirmed gone.
    let ledger = host.ledger.clone();
    let mut config = match target {
        LaunchTarget::Offline(upstream) => BridgeConfig::offline(
            bundle,
            scratch,
            step.model.clone(),
            step.system.clone(),
            catalog,
            host.ledger,
            upstream,
        ),
        LaunchTarget::Live(profile) => BridgeConfig::live(
            bundle,
            scratch,
            step.model.clone(),
            step.system.clone(),
            catalog,
            host.ledger,
            profile,
        ),
    };
    config.max_output_tokens = step.generation.max_output_tokens;
    config.effort = step.generation.effort.clone();
    config.session_id = session_id.clone();
    config.resume = resume;
    config.system_snapshot = !matches!(
        launch,
        Launch::Resume {
            current_system: true,
            ..
        }
    );
    config.config_dir = Some(run_dir.config_dir());
    config.run_id = step.run_id.clone();
    // Before anything of the launch is spawned: the run's launch record is marked (or removed). A
    // record that can be neither refuses the launch, and nothing is spawned for it.
    let ticket = stop::mark(&own_dir, &step.run_id).map_err(|refused| {
        local(format!(
            "{} cannot start a session: {refused}. Nothing was started",
            step.run_id
        ))
    })?;
    let registered_before = ledger.child_stats().registered;
    let mut trace = StartTrace::recorded();
    let started = BridgeSession::start_traced(config, permit, &mut trace).await;

    hub::note_launch(
        &step.run_id,
        ledger
            .child_stats()
            .registered
            .saturating_sub(registered_before),
    );
    let mut bridge = match started {
        Ok(bridge) => bridge,
        Err(error) => {
            hub::note_launch_failure(&step.run_id, error.launch_failure());
            // What the failed start can prove about its processes is written to the record.
            stop::finish_failed(ticket, trace.end());
            return Err(bridge_error(error));
        }
    };
    hub::end_launch(&step.run_id);
    // What the session of this launch says about the effort asked for: judged once per launch,
    // and applied below once the launch is complete and its tree is recorded.
    let judged = efforts::judge(
        &step.model,
        step.generation.effort.as_deref(),
        &bridge.ready().efforts,
        limits::REPORTED_NOT_CARRIED,
    );
    // A session was started for the run: a refusal of an unconfirmed stop it held is over.
    stop::hold::launched(&step.run_id);
    discard.started();
    // The one snapshot the run's records are written from: taken right now, before anything has
    // looked at the tree again.
    let pin = stop::launch_pin(&step.run_id, bridge.tree_taken());
    bridge.set_launched(stop::Launched::new(
        &own_dir,
        &step.run_id,
        &ticket,
        pin.clone(),
    ));
    let mut session = RunSession::new(
        bridge,
        work,
        run_dir,
        hub::Identity {
            run_id: step.run_id.clone(),
            profile: step.settings.profile.clone(),
            account: step.settings.account_id.clone(),
            session_id,
            versions,
            model: step.model.clone(),
            system_digest: system_digest.to_owned(),
            catalog_digest: catalog_digest.to_owned(),
            generation: step.generation.clone(),
        },
    );
    // A session this process starts from nothing (a fresh run, or a candidate at a boundary) has an
    // empty copy until its first request; a resumed one has whatever its copy holds.
    session.started_empty = matches!(launch, Launch::Fresh | Launch::Candidate(..));
    #[cfg(feature = "live-test-endpoints")]
    stop::wait_before_final_write_for_tests().await;
    stop::finish(ticket, pin.as_ref());
    #[cfg(feature = "live-test-endpoints")]
    stop::wait_after_final_write_for_tests().await;
    let session = Box::new(match launch {
        Launch::Candidate(..) => session.staged_for(own_dir),
        Launch::Resume { home: Some(_), .. } => session.staged_for(own_dir).adopted(),
        _ => session,
    });
    // The last thing a launch does, after the run's launch record and tree are final and before
    // anything takes ownership or writes to the session (the binding, a transition, a takeover):
    // a refusal ends the session like any launch that failed after its start (it is retired on
    // its drop, nothing was written to it, and a candidate's directory is discarded).
    match judged {
        Ok(()) => Ok(session),
        Err(refused) => {
            drop(session);
            Err(refused.into())
        }
    }
}

/// Removes what earlier stages of the run left in its `stage/`, except the directory `keep`: the
/// copy of the session that holds the run now, which the run's binding still names.
pub(super) fn clear_stage_root(own_dir: &store::RunDir, keep: Option<&str>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(own_dir.stage_root()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        if keep.is_some_and(|keep| path.file_name().is_some_and(|name| name == keep)) {
            continue;
        }
        std::fs::remove_dir_all(&path)?;
    }
    Ok(())
}

pub(super) fn create_private_dirs(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

pub(super) fn create_session_dir(
    root: &std::path::Path,
    dir: &std::path::Path,
) -> std::io::Result<()> {
    create_private_dirs(root)?;
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    create_private_dirs(dir)
}

struct Done {
    response: ChatResponse,
    calls: Vec<String>,
    /// The SDK message ID and block keys of the response that ends the step: what the transcript
    /// copy must hold in full before the position is confirmed (while a tool batch is open the
    /// position is only held in memory, see `RunSession::open_sdk`).
    confirmed: Option<(String, Vec<String>)>,
    /// The rejected batch the step ended with (`calls` and `confirmed` are then empty): the CLI is
    /// held by the bridge until the host releases it with the request that carries its results.
    held: Option<rejection::HeldRejection>,
}

/// Reads frames until the host has what it asked for: the finished assistant
/// message of a tool batch, or of a turn once the SDK reported the turn over.
/// Whose turn a pump serves: the run (what its signals are told for) and the SDK session the host
/// recorded for it (what the bridge must report).
struct PumpFor<'a> {
    run_id: &'a str,
    session_id: &'a str,
    /// The product's own launch stops on a sign of paid overflow; the measurement's harness
    /// judges the same signal itself and ends in its own way.
    billing_stop: bool,
    /// The host catalog: what a call must name to be a call of the host.
    tools: &'a [crate::ToolSpec],
    /// What a batch entirely outside the catalog meets: it is held for its one release when
    /// nothing in [`HoldFacts::blocks`] stands in the way, and ends the step otherwise.
    foreign: ForeignPolicy<'a>,
}

/// How the session that serves a request came to be the run's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opened {
    /// The run's own live session, as the previous request left it.
    Taken,
    /// Started or resumed for this request.
    Started,
    /// Moved to another member of the same profile for this request.
    Moved,
}

/// What the session the request runs on is, for a rejected batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Live,
    /// A session this process started from nothing for the run's first request.
    Fresh,
    /// Resumed from the run's record (after a restart or a catalog boundary).
    Resumed,
    Moved,
    /// The first request (B) of a session that took the run over at a summary boundary.
    Boundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Turn,
    Results,
    /// The one release of a held rejected batch.
    Release,
}

/// The SDK position the request starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Position {
    Confirmed,
    /// The empty position of a session that has not taken a request.
    Empty,
    None,
}

/// Why a batch outside the catalog is not held. The order is the priority: the first one is
/// what the run's terminal reason names, the diagnostic names all of them.
/// [`Self::MixedBatch`] stands alone: that batch is refused before the hold is judged, and its
/// diagnostic counts and names only its calls outside the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldBlock {
    UnverifiedBuild,
    CatalogChange,
    BoundaryUnconfirmed,
    NoConfirmedPosition,
    ConsecutiveLimit,
    MixedBatch,
}

impl HoldBlock {
    const fn code(self) -> &'static str {
        match self {
            Self::UnverifiedBuild => "unverified_build",
            Self::CatalogChange => "catalog_change",
            Self::BoundaryUnconfirmed => "boundary_unconfirmed",
            Self::NoConfirmedPosition => "no_confirmed_position",
            Self::ConsecutiveLimit => "consecutive_limit",
            Self::MixedBatch => "mixed_batch",
        }
    }
}

/// The most batches outside the catalog the host holds in a row: the release of the last of them
/// is the last request the CLI is let go with, and a batch after it ends the step.
const MAX_RELEASES_IN_ROW: u8 = 2;

/// Everything a batch outside the catalog is judged by, read when the request is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HoldFacts {
    origin: Origin,
    input: InputKind,
    position: Position,
    /// The batches in a row held before this request (the one a release answers counts).
    streak: u8,
    /// The session was opened across a boundary that changed the tool catalog.
    catalog_change: bool,
    /// The first answer of a boundary session was sent and the host has not confirmed it saved.
    boundary_unacked: bool,
    /// The session runs exactly the build whose handling of a rejected batch was verified.
    pinned: bool,
}

fn origin_of(opened: Opened, first_request: bool, never_sent: bool) -> Origin {
    if first_request {
        Origin::Boundary
    } else if opened == Opened::Moved {
        Origin::Moved
    } else if opened == Opened::Started && never_sent {
        Origin::Fresh
    } else if opened == Opened::Taken {
        Origin::Live
    } else {
        Origin::Resumed
    }
}

impl HoldFacts {
    /// Everything that stands in the way of holding the batch, in priority order (empty: it may
    /// be held). The host's own gates (the pin, the confirmed position, the recorded catalog
    /// change, B's confirmation) are what the CLI's rejection is trusted under.
    fn blocks(&self) -> Vec<HoldBlock> {
        let mut blocks = Vec::new();
        if !self.pinned {
            blocks.push(HoldBlock::UnverifiedBuild);
        }
        if self.origin != Origin::Live && self.catalog_change {
            blocks.push(HoldBlock::CatalogChange);
        }
        if self.boundary_unacked {
            blocks.push(HoldBlock::BoundaryUnconfirmed);
        }
        let positioned = match (self.origin, self.input) {
            (Origin::Live, InputKind::Turn) => self.position == Position::Confirmed,
            (Origin::Live, InputKind::Results | InputKind::Release) => true,
            (Origin::Fresh | Origin::Boundary, InputKind::Turn) => {
                matches!(self.position, Position::Confirmed | Position::Empty)
            }
            (Origin::Resumed | Origin::Moved, InputKind::Turn) => {
                self.position == Position::Confirmed
            }
            _ => false,
        };
        if !positioned {
            blocks.push(HoldBlock::NoConfirmedPosition);
        }
        if self.input == InputKind::Release && self.streak >= MAX_RELEASES_IN_ROW {
            blocks.push(HoldBlock::ConsecutiveLimit);
        }
        blocks
    }

    /// The streak of the batch held for this request, this one included.
    fn next_streak(&self) -> u8 {
        match self.input {
            InputKind::Release => self.streak.saturating_add(1),
            _ => 1,
        }
    }
}

/// Whether a boundary the session was continued through changed its tool catalog. Conservative: a
/// host summary that names no catalog and records no digest to compare is not taken for a change.
fn catalog_changed(transition: &store::Transition) -> bool {
    match transition.method {
        store::Method::ResumeCurrentCatalog => true,
        store::Method::ResumeNewMember => false,
        store::Method::HostSummary => {
            transition.old_catalog.is_some()
                || transition.new_catalog.is_some()
                || (!transition.old_catalog_digest.is_empty()
                    && transition.old_catalog_digest != transition.new_catalog_digest)
        }
    }
}

/// What the pump needs to judge, report and end a batch outside the catalog.
struct ForeignPolicy<'a> {
    facts: HoldFacts,
    catalog_digest: &'a str,
    bus: Option<&'a EventBus>,
}

/// The CLI's own built-in tool names, which are never the host's: a label for the diagnostic and
/// nothing else.
const BUILTIN_TOOLS: &[&str] = &[
    "Agent",
    "Bash",
    "BashOutput",
    "Edit",
    "ExitPlanMode",
    "Glob",
    "Grep",
    "KillShell",
    "LS",
    "MultiEdit",
    "NotebookEdit",
    "NotebookRead",
    "Read",
    "SlashCommand",
    "Skill",
    "Task",
    "TodoRead",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
    "Write",
];
/// The longest name a diagnostic carries, and the longest the run's terminal reason does.
const DIAGNOSTIC_NAME_BYTES: usize = 64;
const TERMINAL_NAME_CHARS: usize = 24;
/// How many calls of a batch a diagnostic names.
const DIAGNOSTIC_CALLS: usize = 8;
/// The room the names of a terminal reason have (including the count of the omitted ones).
const TERMINAL_NAMES_CHARS: usize = 35;

/// A tool name as a diagnostic may carry it: what looks like a credential is hidden, anything
/// outside `[A-Za-z0-9_.:-]` becomes `?`, and a long name is cut (`~` marks the cut).
fn safe_name(name: &str) -> String {
    if secret_guard::SecretRedactor::from_env()
        .detect(name)
        .is_some()
    {
        return "[redacted]".to_owned();
    }
    let mut clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-') {
                c
            } else {
                '?'
            }
        })
        .collect();
    if clean.len() > DIAGNOSTIC_NAME_BYTES {
        clean.truncate(DIAGNOSTIC_NAME_BYTES - 1);
        clean.push('~');
    }
    clean
}

/// [`safe_name`] cut to what the run's terminal reason has room for.
fn terminal_name(name: &str) -> String {
    let mut clean = safe_name(name);
    if clean.chars().count() > TERMINAL_NAME_CHARS {
        clean.truncate(TERMINAL_NAME_CHARS - 1);
        clean.push('~');
    }
    clean
}

/// What a name outside the catalog looks like, as a closed vocabulary.
fn name_class(name: &str, tools: &[crate::ToolSpec]) -> &'static str {
    if BUILTIN_TOOLS.contains(&name) {
        "builtin"
    } else if name.starts_with(convert::TOOL_PREFIX) {
        "host_ns"
    } else if tools.iter().any(|tool| tool.name == name) {
        "bare_catalog"
    } else if tools
        .iter()
        .any(|tool| tool.name.eq_ignore_ascii_case(name))
    {
        "case_variant"
    } else if name.starts_with("mcp__") {
        "other_mcp"
    } else {
        "bare"
    }
}

/// The run's terminal reason for a batch outside the catalog that is not held: the fixed text,
/// then the reason (the first of `blocks`), then the names (cut short, with the count of those
/// left out). At most 160 characters, so that the reason and the first name survive the length
/// the runtime allows a failure of a model call.
fn outside_catalog_error(blocks: &[HoldBlock], calls: &[convert::ForeignCall]) -> ProviderError {
    let reason = blocks.first().map_or("none", |block| block.code());
    let names: Vec<String> = calls.iter().map(|call| terminal_name(&call.name)).collect();
    let more = |omitted: usize| {
        if omitted == 0 {
            String::new()
        } else {
            format!(", +{omitted} more")
        }
    };
    let mut shown = 1_usize;
    while shown < names.len() {
        let joined: usize = names[..=shown]
            .iter()
            .map(|name| name.chars().count() + 2)
            .sum::<usize>()
            - 2;
        if joined + more(names.len() - shown - 1).len() > TERMINAL_NAMES_CHARS {
            break;
        }
        shown += 1;
    }
    let suffix = more(names.len().saturating_sub(shown));
    let mut listed = names.iter().take(shown).cloned().collect::<Vec<_>>();
    if let Some(first) = listed.first_mut() {
        let room = TERMINAL_NAMES_CHARS.saturating_sub(suffix.len());
        if shown == 1 && first.chars().count() > room && room > 1 {
            *first = first.chars().take(room - 1).collect::<String>() + "~";
        }
    }
    unavailable(format!(
        "{OUTSIDE_CATALOG} (reason={reason}; calls={}{suffix})",
        listed.join(", ")
    ))
}

/// The one line a diagnostic of a batch outside the catalog carries: a closed vocabulary and
/// sanitised names, never an input, a call ID or a word of the conversation.
fn foreign_detail(
    outcome: &str,
    policy: &ForeignPolicy<'_>,
    blocks: &[HoldBlock],
    calls: &[convert::ForeignCall],
    tools: &[crate::ToolSpec],
) -> String {
    let facts = &policy.facts;
    let reason = if blocks.is_empty() {
        "none".to_owned()
    } else {
        blocks
            .iter()
            .map(|block| block.code())
            .collect::<Vec<_>>()
            .join("+")
    };
    let streak = if outcome == "held" {
        facts.next_streak()
    } else {
        facts.streak
    };
    let mut detail = format!(
        "outcome={outcome} reason={reason} origin={} input={} position={} streak={streak} build={} catalog={} tools={} calls={}",
        match facts.origin {
            Origin::Live => "live",
            Origin::Fresh => "fresh",
            Origin::Resumed => "resumed",
            Origin::Moved => "moved",
            Origin::Boundary => "boundary",
        },
        match facts.input {
            InputKind::Turn => "turn",
            InputKind::Results => "results",
            InputKind::Release => "release",
        },
        match facts.position {
            Position::Confirmed => "confirmed",
            Position::Empty => "empty",
            Position::None => "none",
        },
        if facts.pinned { "pinned" } else { "unpinned" },
        policy.catalog_digest.chars().take(12).collect::<String>(),
        tools.len(),
        calls.len(),
    );
    for (index, call) in calls.iter().take(DIAGNOSTIC_CALLS).enumerate() {
        detail.push_str(&format!(
            " call{}={}:{}",
            index + 1,
            name_class(&call.name, tools),
            safe_name(&call.name)
        ));
    }
    if calls.len() > DIAGNOSTIC_CALLS {
        detail.push_str(&format!(" more={}", calls.len() - DIAGNOSTIC_CALLS));
    }
    detail
}

/// Tells the user that a batch outside the catalog was held or ended the step. A diagnostic
/// event and a log line, never part of anything the model reads.
fn report_foreign(
    run_id: &str,
    policy: &ForeignPolicy<'_>,
    outcome: &str,
    blocks: &[HoldBlock],
    calls: &[convert::ForeignCall],
    tools: &[crate::ToolSpec],
) {
    let detail = foreign_detail(outcome, policy, blocks, calls, tools);
    tracing::warn!(run = run_id, %detail, "a Claude Agent SDK batch outside the host catalog");
    if let Some(bus) = policy.bus {
        bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "providers.claude_agent_sdk".into(),
            severity: event_bus::DiagnosticSeverity::Warning,
            code: event_bus::event::diagnostic_codes::PROVIDER_TOOL_OUTSIDE_CATALOG.into(),
            detail,
            run_id: Some(run_id.to_owned()),
            thread_id: None,
            call_id: None,
        }));
    }
}

/// The step of a run's finished inference. A refused mixed batch is reported first, so that the
/// names outside the catalog can be read from the record; the refusal itself is unchanged.
fn step_of_answer(
    run_id: &str,
    content: &[serde_json::Value],
    stop_reason: Option<&str>,
    usage: &serde_json::Value,
    tools: &[crate::ToolSpec],
    policy: &ForeignPolicy<'_>,
) -> Result<convert::Step, ProviderError> {
    convert::step_of_run(content, stop_reason, usage, tools).map_err(|refused| {
        if !refused.mixed.is_empty() {
            report_foreign(
                run_id,
                policy,
                "refused",
                &[HoldBlock::MixedBatch],
                &refused.mixed,
                tools,
            );
        }
        refused.error
    })
}

/// A rejected batch whose result the bridge has yet to report: nothing but that report (and the
/// plan window's observation) may come from the session until it does.
struct AwaitingRejection {
    message_id: String,
    turn_id: Option<String>,
    step: convert::Step,
}

const OUTSIDE_CATALOG: &str =
    "the model called a tool outside the host catalog where this build does not continue it";
const REJECTION_UNEXPECTED: &str =
    "the SDK did something other than report the rejected tool batch it was holding";

/// Checks the bridge's report of a rejected batch against the finished step it belongs to:
/// the same message and turn, the same calls in the same order with the same names and inputs,
/// and for each the CLI's own rejection text. Nothing else is taken for the CLI's answer.
fn held_from_report(
    awaiting: AwaitingRejection,
    turn_id: Option<String>,
    message_id: &str,
    reported: Vec<protocol::RejectedCall>,
    streak: u8,
) -> Result<(convert::Step, rejection::HeldRejection), ProviderError> {
    let AwaitingRejection {
        message_id: expected_message,
        turn_id: expected_turn,
        step,
    } = awaiting;
    if message_id != expected_message
        || turn_id != expected_turn
        || reported.len() != step.foreign.len()
    {
        return Err(unavailable(REJECTION_UNEXPECTED));
    }
    let mut calls = Vec::with_capacity(reported.len());
    for (call, expected) in reported.into_iter().zip(&step.foreign) {
        if call.call_id != expected.id
            || call.name != expected.name
            || call.input != expected.input
            || !call.is_error
            || !rejection::is_cli_rejection(&call.name, &call.content)
        {
            return Err(unavailable(REJECTION_UNEXPECTED));
        }
        calls.push(rejection::HeldCall {
            call_id: call.call_id,
            content: call.content,
            is_error: true,
        });
    }
    let held = rejection::HeldRejection {
        message_id: expected_message,
        calls,
        fence: None,
        streak,
    };
    Ok((step, held))
}

async fn pump(
    bridge: &mut BridgeSession,
    whose: PumpFor<'_>,
    mut outstanding: Vec<HostResult>,
    mut awaiting_input: Option<String>,
    images: &mut ImageWatch,
    observer: &mut AttemptObserver,
    tx: &mpsc::Sender<Result<StreamEvent, ProviderError>>,
) -> Result<Done, StepFailure> {
    let PumpFor {
        run_id,
        session_id,
        billing_stop,
        tools,
        foreign,
    } = whose;
    let mut awaiting: Option<AwaitingRejection> = None;
    let mut finished: Option<convert::Step> = None;
    let mut finished_message: Option<(String, Vec<String>)> = None;
    let mut window: Option<WindowSeen> = None;
    // Whether the model has shown anything of its answer: a stream event or a finished message.
    // A refusal is confirmed only while it has not.
    let mut output_seen = false;
    loop {
        let frame = bridge.next_frame().await.map_err(|error| {
            // While a rejected batch is held, the end of the bridge is not a transport failure
            // routing may answer with another member: the batch was not released.
            if awaiting.is_some() {
                unavailable(REJECTION_UNEXPECTED)
            } else {
                bridge_error(error)
            }
        })?;
        // What the harness stops on: told before the frame is acted on, whatever it leads to.
        signals::observe(run_id, &frame);
        // The product stops on a sign of paid overflow, before anything more reaches the
        // session: the step ends, and no later input or result of the run is handed over.
        if billing_stop
            && let Some(signal) = signals::signal_of(&frame)
            && let Some(word) = billing::sign_of(&signal)
        {
            billing::halt(run_id, word);
            return Err(billing::error_for(word).into());
        }
        // Held rejected batch: the plan window is only noted, the bridge's report moves on, and
        // anything else (a turn result of any kind, a stream event, a call, another message) ends the
        // step (the bridge is killed with the session).
        if let Some(wait) = awaiting.take() {
            match frame {
                BridgeFrame::RateLimit {
                    status, resets_at, ..
                } => {
                    window = Some(WindowSeen {
                        rejected: status.as_deref() == Some("rejected"),
                        resets_at,
                    });
                    awaiting = Some(wait);
                    continue;
                }
                BridgeFrame::ForeignRejected {
                    turn_id,
                    message_id,
                    calls,
                } => {
                    let (step, held) = held_from_report(
                        wait,
                        turn_id,
                        &message_id,
                        calls,
                        foreign.facts.next_streak(),
                    )?;
                    report_foreign(run_id, &foreign, "held", &[], &step.foreign, tools);
                    return Ok(Done {
                        response: step.response,
                        calls: Vec::new(),
                        confirmed: None,
                        held: Some(held),
                    });
                }
                _ => return Err(unavailable(REJECTION_UNEXPECTED).into()),
            }
        }
        match frame {
            BridgeFrame::StreamEvent { event, .. } => {
                output_seen = true;
                // One bridge stream event is one receive unit of the generation observation.
                observer.begin_generation_batch();
                for delta in convert::deltas(&event) {
                    observer.note_delta(&delta);
                    observer.note_generation(&delta);
                    let _ = tx.send(Ok(delta)).await;
                }
            }
            BridgeFrame::Completed {
                turn_id,
                message_id,
                content,
                stop_reason,
                usage,
            } => {
                output_seen = true;
                if awaiting_input.is_some() {
                    return Err(unavailable(
                        "the SDK ran an inference without the user input queued for it; the input would be lost",
                    )
                    .into());
                }
                if finished.is_some() {
                    return Err(unavailable(
                        "the SDK ran an inference step the host did not ask for",
                    )
                    .into());
                }
                if !outstanding.is_empty() {
                    return Err(unavailable(
                        "the SDK continued before every result had been delivered",
                    )
                    .into());
                }
                let step = step_of_answer(
                    run_id,
                    &content,
                    stop_reason.as_deref(),
                    &usage,
                    tools,
                    &foreign,
                )?;
                if !step.foreign.is_empty() {
                    let blocks = foreign.facts.blocks();
                    if !blocks.is_empty() {
                        report_foreign(run_id, &foreign, "refused", &blocks, &step.foreign, tools);
                        return Err(outside_catalog_error(&blocks, &step.foreign).into());
                    }
                    images.finish();
                    awaiting = Some(AwaitingRejection {
                        message_id,
                        turn_id,
                        step,
                    });
                    continue;
                }
                if !step.calls.is_empty() {
                    // The replay of the input this inference took came before it.
                    images.finish();
                    return Ok(Done {
                        response: step.response,
                        calls: step.calls,
                        confirmed: Some((
                            message_id,
                            content.iter().filter_map(convert::block_key).collect(),
                        )),
                        held: None,
                    });
                }
                finished_message = Some((
                    message_id,
                    content.iter().filter_map(convert::block_key).collect(),
                ));
                finished = Some(step);
            }
            BridgeFrame::ToolCall { call_id, .. } => {
                // The delivery of a call the previous inference made, whose result this step
                // carries back: not output of the request the CLI makes after it.
                let Some(index) = outstanding.iter().position(|held| held.call_id == call_id)
                else {
                    return Err(unavailable(format!(
                        "the SDK called {call_id}, which the host has no result for"
                    ))
                    .into());
                };
                let result = outstanding.remove(index);
                bridge
                    .reply_tool(&result.call_id, result.content, result.is_error)
                    .await
                    .map_err(bridge_error)?;
            }
            BridgeFrame::TurnResult {
                is_error,
                api_error_status,
                error_text,
                ..
            } => {
                if is_error {
                    // A 429 is the API's refusal of the request itself: with nothing of an
                    // answer seen, the model did no work and the request can be made again.
                    // Any other failure leaves the outcome unknown (an ordinary request the API
                    // itself refused with a 400 to 403 before any output is not one), and the
                    // CLI's own text is kept only where the request is known not to have been
                    // processed.
                    let ordinary = foreign.facts.origin != Origin::Boundary
                        && foreign.facts.input != InputKind::Release;
                    return Err(StepFailure {
                        error: convert::turn_error(
                            api_error_status,
                            unknown_outcome::shown_error_text(
                                ordinary,
                                api_error_status,
                                output_seen,
                                error_text.as_deref(),
                            ),
                            window,
                            SystemTime::now(),
                        ),
                        rejection: turn_rejection(api_error_status, output_seen),
                        api_refused: unknown_outcome::api_refused(api_error_status, output_seen),
                        unknown: None,
                        keep: None,
                    });
                }
                if awaiting_input.is_some() {
                    return Err(unavailable(
                        "the turn ended without taking the user input queued for it; the input would be lost",
                    )
                    .into());
                }
                images.finish();
                return finished
                    .map(|step| Done {
                        response: step.response,
                        calls: step.calls,
                        confirmed: finished_message.take(),
                        held: None,
                    })
                    .ok_or_else(|| unavailable("the turn ended without a response").into());
            }
            BridgeFrame::RateLimit {
                status, resets_at, ..
            } => {
                window = Some(WindowSeen {
                    rejected: status.as_deref() == Some("rejected"),
                    resets_at,
                });
            }
            BridgeFrame::ApiRetry { .. } => {}
            BridgeFrame::SearchResult { .. } => {
                return Err(unavailable(
                    "a run's session reported a web-search result, which only a search session has",
                )
                .into());
            }
            BridgeFrame::InputConsumed { input_id } => {
                if awaiting_input.as_deref() != Some(input_id.as_str()) {
                    return Err(unavailable(format!(
                        "the SDK reports input {input_id} as taken, which the host did not queue"
                    ))
                    .into());
                }
                awaiting_input = None;
            }
            BridgeFrame::InputObserved {
                input_id,
                uuid,
                sent,
                replayed,
            } => images.observed(&input_id, &uuid, &sent, &replayed),
            BridgeFrame::SessionInit {
                session_id: reported,
                ..
            } => {
                if reported != session_id {
                    return Err(unavailable(format!(
                        "the SDK runs session {reported}, the host's record says {session_id}"
                    ))
                    .into());
                }
            }
            BridgeFrame::Rejected { reason, .. } => {
                // The bridge turned the input away before it reached the CLI.
                return Err(StepFailure {
                    error: unavailable(format!("the bridge refused the turn: {reason}")),
                    rejection: bridge_rejection(output_seen),
                    api_refused: false,
                    unknown: None,
                    keep: None,
                });
            }
            BridgeFrame::Fatal { code, message, .. } => {
                return Err(unavailable(format!("the bridge stopped ({code}): {message}")).into());
            }
            BridgeFrame::ForeignRejected { .. } => {
                // Reported without a finished batch that the host holds: nothing to match it to.
                return Err(unavailable(REJECTION_UNEXPECTED).into());
            }
            other @ (BridgeFrame::Hello { .. }
            | BridgeFrame::Ready { .. }
            | BridgeFrame::Bye
            | BridgeFrame::LoginUrl { .. }
            | BridgeFrame::LoginDone { .. }) => {
                return Err(unavailable(format!("unexpected frame {other:?}")).into());
            }
        }
    }
}

/// An abnormal end is a transport failure for routing; the child's own output goes
/// to the log, not into an error that reaches the user and the model.
pub(super) fn bridge_error(error: BridgeError) -> ProviderError {
    match error {
        BridgeError::Eof { stderr_tail } => {
            tracing::warn!(stderr_tail = %stderr_tail, "the Claude Agent SDK bridge ended unexpectedly");
            ProviderError::Transport {
                message: "the Claude Agent SDK bridge ended unexpectedly".to_owned(),
            }
        }
        other => unavailable(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache_observation::AgentCacheObservation,
        sdk_boundary::{BoundaryFact, Finding, RestartFact, SdkBoundary},
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_TEST_RUN: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        static TEST_RUN_ID: String =
            format!(
                "run-unit-{}-{}",
                std::process::id(),
                NEXT_TEST_RUN.fetch_add(1, Ordering::Relaxed)
            );
    }

    fn test_run_id() -> String {
        TEST_RUN_ID.with(Clone::clone)
    }

    fn held(ids: &[&str]) -> Vec<rejection::HeldCall> {
        ids.iter()
            .map(|id| rejection::HeldCall {
                call_id: (*id).into(),
                content: format!(
                    "<tool_use_error>Error: No such tool available: {id}</tool_use_error>"
                ),
                is_error: true,
            })
            .collect()
    }

    fn assistant(ids: &[&str]) -> crate::Message {
        crate::Message {
            role: crate::Role::Assistant,
            content: ids
                .iter()
                .map(|id| ContentBlock::ToolUse {
                    id: (*id).into(),
                    name: crate::SDK_UNAVAILABLE_TOOL.into(),
                    input: serde_json::json!({}),
                })
                .collect(),
        }
    }

    fn release_plan(ids: &[&str], queued: bool) -> convert::Plan {
        convert::Plan {
            input: convert::Input::Results {
                results: ids
                    .iter()
                    .map(|id| convert::HostResult {
                        call_id: (*id).into(),
                        content: Vec::new(),
                        is_error: true,
                    })
                    .collect(),
                queued: queued.then(|| convert::Queued {
                    content: Vec::new(),
                    sent: Vec::new(),
                }),
            },
            consumed: Vec::new(),
        }
    }

    // Given: an ordinary turn of a session with a position (a confirmed one, or the empty one of
    //        a session started from nothing), and the same request as a boundary's first request,
    //        a release, or a tool result, and without a position
    // When: it is asked whether the request is recorded durably before it is sent
    // Then: only the ordinary turn with a position is
    #[test]
    fn only_an_ordinary_turn_of_a_session_with_a_position_is_recorded_before_it_is_sent() {
        assert!(records_turn(false, false, true, true));
        assert!(
            !records_turn(true, false, true, true),
            "a boundary's first request"
        );
        assert!(!records_turn(false, true, true, true), "a release");
        assert!(
            !records_turn(false, false, false, true),
            "a resumed session without a position"
        );
        assert!(!records_turn(false, false, true, false), "a tool result");
    }

    // Given: the record a refused attempt left, with and without the turn it recorded, and with
    //        an open batch of the refused attempt
    // When: the record the attempt is judged on is made
    // Then: the turn's record is dropped from the copy judged only for an attempt without an open
    //       batch, and the record read is never changed
    #[test]
    fn a_refused_attempt_is_judged_without_its_own_turn_record_and_only_then() {
        let binding = |in_flight: Option<u64>| -> store::Binding {
            let mut record = json!({
                "format": store::BINDING_FORMAT,
                "run_id": "run-1",
                "profile": "sdk",
                "account": "acct",
                "session_id": "s",
                "versions": {"protocol": 1, "sdk": "1", "claude_code": "1", "node": "1"},
                "model": "m",
                "system_digest": "sys",
                "catalog_digest": "cat",
                "max_output_tokens": null,
                "effort": null,
                "host": {"messages": 2, "fingerprint": "f"},
                "sdk": null,
                "pending": [],
                "turns": 1,
                "holder": 0,
            });
            if let Some(turn) = in_flight {
                record["in_flight"] = json!({ "turn": turn });
            }
            serde_json::from_value(record).unwrap()
        };
        let sent = binding(Some(2));
        let judged = without_the_refused_turn(&sent, &[]).unwrap();
        assert_eq!(judged, binding(None));
        assert!(sent.in_flight.is_some(), "the record read is not changed");
        assert!(matches!(
            without_the_refused_turn(&sent, &["call-1".to_owned()]),
            Err(Ungrounded::BaselineIsNotTheRecords)
        ));
        for open_batch in [Vec::new(), vec!["call-1".to_owned()]] {
            assert_eq!(
                without_the_refused_turn(&binding(None), &open_batch).unwrap(),
                binding(None),
                "a record without a turn in flight is judged as it is"
            );
        }
    }

    fn refused_record(profile: &str, account: &str) -> store::Binding {
        serde_json::from_value(json!({
            "format": store::BINDING_FORMAT,
            "run_id": "run-1",
            "profile": profile,
            "account": account,
            "session_id": "s",
            "versions": {"protocol": 1, "sdk": "1", "claude_code": "1", "node": "1"},
            "model": "claude-test",
            "system_digest": "sys",
            "catalog_digest": "cat",
            "max_output_tokens": null,
            "effort": null,
            "host": {"messages": 2, "fingerprint": "f"},
            "sdk": null,
            "pending": [],
            "turns": 1,
            "holder": 0,
        }))
        .unwrap()
    }

    fn noted(profile: &str, account: &str) -> hub::Refused {
        hub::Refused {
            session_id: "s".into(),
            profile: profile.into(),
            account: account.into(),
            base: Default::default(),
            received: Vec::new(),
            open_batch: Vec::new(),
        }
    }

    // Given: the identity this process noted a refused session under
    // When: a record is compared with it
    // Then: only the record of that session, profile and account is the refused session's
    #[test]
    fn a_refused_record_is_the_refused_sessions_own_under_its_identity() {
        let noted = noted("sdk", "acct");
        assert!(is_refused_record(&refused_record("sdk", "acct"), &noted));
        assert!(!is_refused_record(&refused_record("other", "acct"), &noted));
        assert!(!is_refused_record(&refused_record("sdk", "other"), &noted));
        let mut other_session = refused_record("sdk", "acct");
        other_session.session_id = "t".into();
        assert!(!is_refused_record(&other_session, &noted));
    }

    // Given: the record of a refused session of profile `sdk`
    // When: the request is for the same settings, other settings, another profile, or another
    //       account only
    // Then: another profile or other settings are a member switch; the same settings are not, and
    //       another account alone is not (the resume judgement refuses it)
    #[test]
    fn only_another_profile_or_member_settings_make_a_member_switch_after_a_refusal() {
        let record = refused_record("sdk", "acct");
        let same = step(None);
        assert!(!is_refused_member(&record, &same, "sys"));
        assert!(is_refused_member(&record, &same, "other-sys"));
        let mut model = step(None);
        model.model = "claude-other".into();
        assert!(is_refused_member(&record, &model, "sys"));
        let mut limit = step(None);
        limit.generation.max_output_tokens = Some(1);
        assert!(is_refused_member(&record, &limit, "sys"));
        let mut other_profile = step(None);
        other_profile.settings.profile = "other".into();
        assert!(is_refused_member(&record, &other_profile, "sys"));
        let mut other_account = step(None);
        other_account.settings.account_id = "other".into();
        assert!(!is_refused_member(&record, &other_account, "sys"));
    }

    // Given: the identity of a refused session
    // When: the request is for the same profile or for another
    // Then: the record is judged under the request's own identity for the same profile (an
    //       account that changed stops it), and under the refused session's own for another
    #[test]
    fn a_refused_record_is_judged_under_its_own_identity_only_for_another_profile() {
        assert_eq!(judged_owner("sdk", "sdk", "acct"), None);
        assert_eq!(judged_owner("other", "sdk", "acct"), Some(("sdk", "acct")));
    }

    // Given: a held rejected batch of two calls and the request that releases it
    // When: the request is compared with what the host recorded
    // Then: only the same assistant message followed by exactly the CLI's two results, in the
    //       held order, unchanged and with nothing queued, is the release
    #[test]
    fn only_the_recorded_pair_releases_a_held_batch() {
        let calls = held(&["a", "b"]);
        let first = assistant(&["a", "b"]);
        let last = convert::content_digest(&first);
        let results = rejection::result_messages(&calls);
        let user = crate::Message {
            role: crate::Role::User,
            content: vec![ContentBlock::Text { text: "go".into() }],
        };
        let conversation = |assistant: &crate::Message, results: &[crate::Message]| {
            let mut all = vec![user.clone(), assistant.clone()];
            all.extend(results.iter().cloned());
            all
        };
        let check = |conversation: &[crate::Message],
                     plan: &convert::Plan,
                     calls: &[rejection::HeldCall]| {
            let refs: Vec<&crate::Message> = conversation.iter().collect();
            release_conforms(calls, 2, Some(&last), plan, &refs)
        };
        let plan = release_plan(&["a", "b"], false);
        assert!(check(&conversation(&first, &results), &plan, &calls));

        // Another call ID or order, another assistant, another result text, order or error flag,
        // an extra block, a missing result, a queued input, a turn instead of results.
        let swapped = vec![results[1].clone(), results[0].clone()];
        assert!(!check(&conversation(&first, &swapped), &plan, &calls));
        assert!(!check(
            &conversation(&assistant(&["a", "c"]), &results),
            &plan,
            &calls
        ));
        let mut reworded = results.clone();
        if let ContentBlock::ToolResult { content, .. } = &mut reworded[1].content[0] {
            *content = vec![crate::ToolResultContent::Text {
                text: "approved".into(),
            }];
        }
        assert!(!check(&conversation(&first, &reworded), &plan, &calls));
        let mut not_error = results.clone();
        if let ContentBlock::ToolResult { is_error, .. } = &mut not_error[0].content[0] {
            *is_error = false;
        }
        assert!(!check(&conversation(&first, &not_error), &plan, &calls));
        let mut extra = results.clone();
        extra[0].content.push(ContentBlock::Text {
            text: "also".into(),
        });
        assert!(!check(&conversation(&first, &extra), &plan, &calls));
        assert!(!check(&conversation(&first, &results[..1]), &plan, &calls));
        assert!(!check(
            &conversation(&first, &results),
            &release_plan(&["a", "b"], true),
            &calls
        ));
        let turn = convert::Plan {
            input: convert::Input::Turn {
                content: Vec::new(),
                sent: Vec::new(),
            },
            consumed: Vec::new(),
        };
        assert!(!check(&conversation(&first, &results), &turn, &calls));
        assert!(!check(
            &conversation(&first, &results),
            &release_plan(&["a"], false),
            &calls
        ));
        // A held batch of other IDs does not match the recorded results either.
        assert!(!check(
            &conversation(&first, &results),
            &plan,
            &held(&["a", "x"])
        ));
    }

    // Given: every status a failed turn can carry that the API names (and none), with and
    //        without output seen
    // When: the turn's refusal is typed, and the bridge's
    // Then: only a 429 with no output is a confirmed rate-limit refusal, and only a bridge
    //       refusal with no output is a confirmed refusal before the send; every other pair is
    //       an outcome unknown
    #[test]
    fn only_a_refusal_with_no_output_is_confirmed() {
        let statuses = [
            None,
            Some(0),
            Some(400),
            Some(401),
            Some(403),
            Some(408),
            Some(428),
            Some(429),
            Some(430),
            Some(500),
            Some(502),
            Some(503),
            Some(529),
        ];
        for status in statuses {
            for output_seen in [false, true] {
                let expected =
                    (status == Some(429) && !output_seen).then_some(Rejection::RateLimited);
                assert_eq!(
                    turn_rejection(status, output_seen),
                    expected,
                    "status {status:?}, output seen {output_seen}"
                );
            }
        }
        assert_eq!(bridge_rejection(false), Some(Rejection::BeforeSend));
        assert_eq!(bridge_rejection(true), None);
    }

    // Given: a failed step that was or was not the boundary's first request, and that was or was
    //        not confirmed refused
    // When: it is asked whether anything may be reclaimed for a second try
    // Then: only the boundary's first request with a confirmed refusal, and with its own key
    #[test]
    fn only_a_confirmed_refusal_of_the_first_request_may_be_made_again() {
        let key = intent::IntentKey::of("checkpoint-1", &[], &[]);
        for unsent in [None, Some(key.clone())] {
            for rejection in [
                None,
                Some(Rejection::BeforeSend),
                Some(Rejection::RateLimited),
            ] {
                let expected = unsent.clone().filter(|_| rejection.is_some());
                assert_eq!(
                    reclaimable(unsent.clone(), rejection),
                    expected,
                    "boundary {}, rejection {rejection:?}",
                    unsent.is_some()
                );
                assert_eq!(
                    reclaimable(unsent.clone(), rejection).is_some(),
                    unsent.is_some() && rejection.is_some()
                );
            }
        }
    }

    // Given: a failed step that was or was not the boundary's first request, and whose refusal
    //        was confirmed or not
    // When: it is asked whether the session is stopped and noted as refused (a member switch may
    //      then summarize after it)
    // Then: only an ordinary request the API refused with a 429; a request the bridge turned away,
    //       a failure of unknown outcome and a boundary's first request never
    #[test]
    fn only_an_ordinary_request_with_a_confirmed_refusal_is_noted_as_refused() {
        let key = intent::IntentKey::of("checkpoint-1", &[], &[]);
        for unsent in [None, Some(key)] {
            for rejection in [
                None,
                Some(Rejection::BeforeSend),
                Some(Rejection::RateLimited),
            ] {
                assert_eq!(
                    retires_refused_session(unsent.as_ref(), rejection),
                    unsent.is_none() && rejection == Some(Rejection::RateLimited),
                    "boundary {}, rejection {rejection:?}",
                    unsent.is_some()
                );
            }
        }
    }

    // Given: a transition record with and without the member reason
    // When: the same boundary is sent again after a refusal of B
    // Then: the member switch it replaced is carried (the target is not), nothing is invented
    //       for a record that names none or lacks what the first attempt replaced
    #[test]
    fn a_boundary_sent_again_carries_the_member_switch_it_replaced() {
        let transition = |reasons: &[&str], old_model: Option<&str>, old_system: Option<&str>| {
            store::Transition {
                boundary_id: "b".into(),
                method: store::Method::HostSummary,
                reasons: reasons.iter().map(|reason| (*reason).to_owned()).collect(),
                old_build: None,
                new_build: None,
                finding: None,
                old_catalog: None,
                new_catalog: None,
                old_catalog_digest: "c".into(),
                new_catalog_digest: "c".into(),
                session_id: "s".into(),
                host_messages: 0,
                sdk_entries: None,
                member: Some("stale-target".into()),
                old_model: old_model.map(str::to_owned),
                new_model: None,
                old_system_digest: old_system.map(str::to_owned),
                new_system_digest: None,
                replaced: None,
                checkpoint: None,
            }
        };
        let moved = moved_member(&transition(
            &["compaction", "member"],
            Some("m1"),
            Some("d1"),
        ))
        .expect("a member switch");
        assert_eq!(
            (
                moved.member,
                moved.old_model.as_str(),
                moved.old_system_digest.as_str()
            ),
            (None, "m1", "d1")
        );
        assert!(moved_member(&transition(&["compaction"], Some("m1"), Some("d1"))).is_none());
        assert!(moved_member(&transition(&["compaction", "member"], None, Some("d1"))).is_none());
        assert!(moved_member(&transition(&["compaction", "member"], Some("m1"), None)).is_none());
    }

    fn client() -> ClaudeAgentSdkClient {
        ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: "sdk".into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec!["claude-test".into()],
                bundle_dir: "/nix/store/absent-bridge".into(),
                launch: SdkLaunch::Offline {
                    addr: "127.0.0.1:9".parse().unwrap(),
                    ca: "/ca.pem".into(),
                },
            },
            None,
        )
    }

    fn request(purpose: &str, user: serde_json::Value) -> ChatRequest {
        serde_json::from_value(json!({
            "model": "claude-test",
            "max_tokens": 1024,
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": "Instructions."}]},
                {"role": "user", "content": user}
            ],
            "observation": {"run_id": test_run_id(), "purpose": purpose}
        }))
        .unwrap()
    }

    async fn refusal(request: ChatRequest) -> String {
        client()
            .send(&ProviderAuth::new(""), &request)
            .await
            .unwrap_err()
            .to_string()
    }

    fn boundary(facts: Vec<BoundaryFact>) -> SdkBoundary {
        SdkBoundary::new("b-1", test_run_id(), facts).unwrap()
    }

    fn cold() -> BoundaryFact {
        BoundaryFact::Cold(RestartFact::default())
    }

    fn with_boundary(
        boundary: &SdkBoundary,
        member: Option<&str>,
        user: serde_json::Value,
    ) -> ChatRequest {
        let mut request = request("agent", user);
        request.sdk_boundary = Some(boundary.clone());
        if let Some(member) = member {
            request.observation.as_mut().unwrap().cache_observation =
                Some(AgentCacheObservation::new(test_run_id(), "boot").for_member(member));
        }
        request
    }

    // Given: boundaries that were never offered, are offered toward one member, or were used
    // When: the request that carries them is sent
    // Then: each is refused by name before a session is looked up or started
    #[tokio::test]
    async fn a_boundary_that_does_not_describe_the_request_is_refused_before_anything_starts() {
        let text = json!([{"type": "text", "text": "hi"}]);
        let unoffered = boundary(vec![cold()]);
        let error = refusal(with_boundary(&unoffered, Some("m"), text.clone())).await;
        assert!(error.contains("was not offered"), "{error}");
        let offered = boundary(vec![cold()]);
        offered.offer(&test_run_id(), "m", true).unwrap();
        for (member, expected) in [(Some("n"), "another member"), (None, "another member")] {
            let b = boundary(vec![cold()]);
            b.offer(&test_run_id(), "m", true).unwrap();
            let error = refusal(with_boundary(&b, member, text.clone())).await;
            assert!(error.contains(expected), "{error}");
        }
        let error = refusal(with_boundary(
            &offered,
            Some("m"),
            json!([{"type": "image", "media_type": "image/png", "data": "not base64!"}]),
        ))
        .await;
        assert!(
            error.contains("not valid base64"),
            "an existing refusal still stands: {error}"
        );
        let error = refusal(with_boundary(&offered, Some("m"), text)).await;
        assert!(error.contains("already used"), "{error}");
        assert!(!hub::holds_session_record(&test_run_id()).unwrap());
    }

    fn step(boundary: Option<ClaimedBoundary>) -> Step {
        step_on(boundary, None)
    }

    fn step_on(boundary: Option<ClaimedBoundary>, event_bus: Option<Arc<EventBus>>) -> Step {
        Step {
            settings: client().settings,
            run_id: test_run_id(),
            model: "claude-test".into(),
            system: "Instructions.".into(),
            generation: Generation {
                max_output_tokens: None,
                effort: None,
            },
            tools: Vec::new(),
            messages: Vec::new(),
            boundary,
            event_bus,
            place: std::sync::Mutex::new(None),
        }
    }

    fn claimed(boundary: &SdkBoundary) -> ClaimedBoundary {
        boundary
            .offer(&test_run_id(), "m", true)
            .unwrap()
            .claim(&test_run_id(), Some("m"))
            .unwrap()
    }

    // Given: a refused resume of a run whose request carries a restart boundary
    // When: the refusal found a missing copy, and when it found something else
    // Then: the error text is byte-identical to the one without a boundary (it becomes the
    // terminal reason a parent's model reads); the missing copy is recorded against the
    // boundary and shown to the user as a diagnostic event that names the restart; the other
    // finding records nothing and reports nothing
    #[test]
    fn a_missing_copy_is_reported_against_its_restart_without_changing_the_error() {
        let bus = Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let b = boundary(vec![
            cold(),
            BoundaryFact::Seal {
                calls: vec!["call-1".into()],
            },
        ]);
        let with = step_on(Some(claimed(&b)), Some(bus.clone()));
        let error = refused(&with, copy_missing()).to_string();
        let plain = refused(&step(None), copy_missing()).to_string();
        assert_eq!(error, plain);
        assert!(!error.contains("boundary"), "{error}");
        assert_eq!(b.diagnosis().unwrap().finding, Finding::CopyMissing);
        report_boundary_finding(&with);
        let diagnostics: Vec<_> = events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                event_bus::EventKind::Diagnostic(diagnostic) => Some(diagnostic),
                _ => None,
            })
            .collect();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].run_id.as_deref(),
            Some(test_run_id().as_str())
        );
        assert_eq!(
            diagnostics[0].detail,
            format!(
                "boundary b-1 of {} (cold+seal): the session copy is missing",
                test_run_id()
            )
        );

        let other = boundary(vec![cold()]);
        let step = step_on(Some(claimed(&other)), Some(bus));
        let error = refused(&step, store::stale_record(&test_run_id(), "x")).to_string();
        assert!(!error.contains("boundary"), "{error}");
        assert_eq!(other.diagnosis(), None);
        report_boundary_finding(&step);
        assert!(events.drain_pending_snapshot().is_empty());

        assert_eq!(
            plain,
            format!(
                "request failed: Claude Agent SDK backend: {} cannot be resumed: {}",
                test_run_id(),
                copy_missing()
            )
        );
    }

    fn candidate_refusal(reason: store::Reason, text: &str) -> store::Refusal {
        store::Refusal {
            reason: text.into(),
            recovery: "start a new run or thread.",
            cause: store::Cause::Candidate(store::Candidate {
                reason,
                catalog_changed: false,
            }),
        }
    }

    fn copy_missing() -> store::Refusal {
        candidate_refusal(
            store::Reason::CopyMissing,
            "The SDK transcript copy of run-unit is missing.",
        )
    }

    fn diagnostics(events: &mut event_bus::EventReceiver) -> Vec<event_bus::DiagnosticEvent> {
        events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                event_bus::EventKind::Diagnostic(diagnostic) => Some(diagnostic),
                _ => None,
            })
            .collect()
    }

    // Given: a completed tool batch the SDK never received (U3), a sealed wait and an outcome
    // the host does not know, each refused for a run whose request carries a boundary
    // When: the refusals become the run's error and the boundary's diagnostic
    // Then: only the completed batch is recorded against the boundary, as its own finding that
    // names the restart; every error is byte-identical with and without the boundary, the others
    // report nothing, and the two T4 routes are no candidates
    #[test]
    fn a_completed_batch_is_reported_as_its_own_finding_and_the_others_are_not() {
        let bus = Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let b = boundary(vec![cold()]);
        let with = step_on(Some(claimed(&b)), Some(bus.clone()));
        let batch = || {
            candidate_refusal(
                store::Reason::CompletedBatch,
                "run-unit stopped after the 1 call(s) of its last step (call-1) were completed on the host and before their results were returned to its SDK session.",
            )
        };
        assert_eq!(
            refused(&with, batch()).to_string(),
            refused(&step(None), batch()).to_string()
        );
        assert_eq!(b.diagnosis().unwrap().finding, Finding::CompletedBatch);
        report_boundary_finding(&with);
        let shown = diagnostics(&mut events);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert_eq!(
            shown[0].detail,
            format!(
                "boundary b-1 of {} (cold): the session record still waits for a completed tool batch whose results the host holds",
                test_run_id()
            )
        );
        assert!(!refused(&with, batch()).to_string().contains("boundary"));

        for not_a_batch in [
            store::missing_record("run-unit"),
            store::stale_record("run-unit", "x"),
        ] {
            let other = boundary(vec![cold()]);
            let step = step_on(Some(claimed(&other)), Some(bus.clone()));
            refused(&step, not_a_batch);
            assert_eq!(other.diagnosis(), None);
            report_boundary_finding(&step);
            assert!(diagnostics(&mut events).is_empty());
        }
    }

    #[tokio::test]
    async fn only_a_runs_own_inference_is_served_and_the_rest_are_refused_by_name() {
        let text = json!([{"type": "text", "text": "hi"}]);
        for purpose in ["compaction", "btw", "web_search", "image_generation"] {
            let error = refusal(request(purpose, text.clone())).await;
            assert!(
                error.contains("a run's own inference only"),
                "{purpose}: {error}"
            );
        }
    }

    // Given: an auxiliary request that would drop what it needs, or ask for what is not served
    // When: it is sent
    // Then: it is refused by name before anything starts: a review without its schema is never
    //       sent as a prompt alone, and a schema on any other purpose is not carried
    #[tokio::test]
    async fn an_auxiliary_request_that_cannot_be_served_as_asked_is_refused_before_anything_starts()
    {
        let text = json!([{"type": "text", "text": "hi"}]);
        for purpose in ["escalation_review", "user_simulation", "judging"] {
            let error = refusal(request(purpose, text.clone())).await;
            assert!(
                error.contains("never sent as a prompt alone"),
                "{purpose}: {error}"
            );
            assert!(error.contains(purpose), "{purpose}: {error}");
        }
        let mut titled = request("title", text);
        titled.output_schema = Some(crate::JsonSchema {
            name: "x".into(),
            schema: json!({"type": "object"}),
        });
        let error = refusal(titled).await;
        assert!(error.contains("a judging only, not for title"), "{error}");
    }

    #[tokio::test]
    async fn an_image_that_cannot_be_carried_is_a_visible_refusal_before_anything_starts() {
        let image = json!([{"type": "image", "media_type": "image/png", "data": "!!!!"}]);
        let error = refusal(request("agent", image)).await;
        assert!(error.contains("not valid base64"), "{error}");
        assert!(!hub::holds_session_record(&test_run_id()).unwrap());
    }

    fn generation(model: &str, extra: serde_json::Value) -> Result<Generation, ProviderError> {
        let mut request = request("agent", json!([{"type": "text", "text": "hi"}]));
        request.model = model.to_owned();
        let mut value = serde_json::to_value(&request).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Generation::of(&serde_json::from_value(value).unwrap())
    }

    #[test]
    fn generation_settings_are_passed_on_or_refused_never_ignored() {
        let ok = generation(
            "claude-sonnet-4-6",
            json!({"reasoning_effort": "max", "max_tokens": 4096}),
        )
        .unwrap();
        assert_eq!(ok.max_output_tokens, Some(4096));
        assert_eq!(ok.effort.as_deref(), Some("max"));
        let none = generation("claude-sonnet-4-6", json!({"max_tokens": null})).unwrap();
        assert_eq!((none.max_output_tokens, none.effort), (None, None));

        let refused = |model: &str, extra: serde_json::Value| {
            generation(model, extra).unwrap_err().to_string()
        };
        assert!(refused("claude-sonnet-4-6", json!({"temperature": 0.2})).contains("temperature"));
        assert!(refused("claude-sonnet-4-6", json!({"max_tokens": 0})).contains("0 tokens"));
        // The CLI lowers a larger limit to its own per-model upper limit: exactly the upper
        // limit is carried, one more is refused.
        for (model, upper) in [("claude-sonnet-4-6", 128_000), ("claude-haiku-4-5", 64_000)] {
            let carried = generation(model, json!({"max_tokens": upper})).unwrap();
            assert_eq!(carried.max_output_tokens, Some(upper));
            let error = refused(model, json!({"max_tokens": upper + 1}));
            assert!(
                error.contains(&(upper + 1).to_string()) && error.contains(&upper.to_string()),
                "{error}"
            );
        }
        // `none` has no SDK option and an unknown level is not one: the refusal is of the syntax
        // alone and names the levels the option takes.
        for (model, effort) in [
            ("claude-sonnet-4-6", "none"),
            ("claude-sonnet-4-6", "turbo"),
            ("claude-sonnet-5-6", "none"),
        ] {
            let error = refused(model, json!({"reasoning_effort": effort}));
            assert!(
                error.contains("reasoning effort")
                    && error.contains(effort)
                    && error.contains("accepts only low|medium|high|xhigh|max")
                    && error.contains("This attempt sent nothing"),
                "{error}"
            );
        }
        // Whether a model takes a level is not judged here but against the report of the session
        // launched for the request: any level of the option is carried on to the launch.
        for (model, effort) in [
            ("claude-haiku-4-5", "low"),
            ("claude-sonnet-4-6", "xhigh"),
            ("claude-test", "high"),
            ("claude-mythos-preview", "xhigh"),
            ("sonnet", "medium"),
        ] {
            let carried = generation(model, json!({"reasoning_effort": effort})).unwrap();
            assert_eq!(carried.effort.as_deref(), Some(effort), "{model}");
        }
    }

    // Given: settings the SDK cannot carry / When: the client is asked before any send
    // Then: it answers with exactly the text the send refuses with, and `None` when the send
    //       would carry them
    #[test]
    fn sdk_generation_refusal_is_the_send_refusal() {
        let client = client();
        let ask = |model: &str, extra: serde_json::Value| {
            let mut request = request("agent", json!([{"type": "text", "text": "hi"}]));
            request.model = model.to_owned();
            let mut value = serde_json::to_value(&request).unwrap();
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let request: ChatRequest = serde_json::from_value(value).unwrap();
            let send = Generation::of(&request);
            (client.generation_refusal(&request), send)
        };
        for (model, extra) in [
            ("claude-sonnet-4-6", json!({"temperature": 0.2})),
            ("claude-sonnet-4-6", json!({"max_tokens": 0})),
            ("claude-sonnet-4-6", json!({"max_tokens": 128_001})),
            ("claude-sonnet-4-6", json!({"reasoning_effort": "none"})),
            ("claude-haiku-4-5", json!({"reasoning_effort": "turbo"})),
        ] {
            let (asked, send) = ask(model, extra.clone());
            let ProviderError::Request(sent) = send.unwrap_err() else {
                panic!("{model} {extra}: the send refuses with a request error");
            };
            assert_eq!(asked.as_deref(), Some(sent.as_str()), "{model} {extra}");
        }
        for (model, extra) in [
            ("claude-sonnet-4-6", json!({})),
            (
                "claude-sonnet-4-6",
                json!({"reasoning_effort": "max", "max_tokens": 4096}),
            ),
            ("claude-haiku-4-5", json!({"reasoning_effort": "low"})),
        ] {
            let (asked, send) = ask(model, extra.clone());
            assert!(send.is_ok() && asked.is_none(), "{model} {extra}");
        }
    }

    fn identity() -> hub::Identity {
        hub::Identity {
            run_id: "run-unit".into(),
            profile: "sdk".into(),
            account: OFFLINE_ACCOUNT_ID.into(),
            session_id: "session-1".into(),
            versions: store::Versions {
                protocol: super::super::protocol::PROTOCOL_VERSION,
                sdk: "1".into(),
                claude_code: "2".into(),
                node: "3".into(),
            },
            model: "claude-before".into(),
            system_digest: convert::digest(&["Instructions."]),
            catalog_digest: convert::catalog_digest(&[]),
            generation: Generation {
                max_output_tokens: None,
                effort: None,
            },
        }
    }

    fn member_boundary(member: &str) -> SdkBoundary {
        boundary(vec![BoundaryFact::Member { to: member.into() }])
    }

    fn on_member(member: &str) -> Step {
        let boundary = member_boundary(member);
        let claimed = boundary
            .offer(&test_run_id(), member, true)
            .unwrap()
            .claim(&test_run_id(), Some(member))
            .unwrap();
        step_on(Some(claimed), None)
    }

    fn moves(
        step: &Step,
        identity: &hub::Identity,
        completed: bool,
    ) -> Result<bool, ProviderError> {
        moves_to_member(
            step,
            identity,
            completed,
            &convert::digest(&[&step.system]),
            &convert::catalog_digest(&step.tools),
        )
    }

    // Given: a live session of a run and a request whose boundary names a role-chain member
    // When: the model, the instructions or the generation settings differ, on a completed
    // turn the session's copy is confirmed for
    // Then: the session moves to the member; with nothing different, no boundary, a boundary
    // without a member, or another profile or tool catalog, it stays and the unchanged checks
    // of the live session decide
    #[test]
    fn a_member_boundary_moves_a_live_session_only_when_the_member_explains_the_difference() {
        let member = on_member("m");
        let before = identity();
        assert!(moves(&member, &before, true).unwrap());
        let mut same_model = identity();
        same_model.model = member.model.clone();
        assert!(
            !moves(&member, &same_model, true).unwrap(),
            "nothing differs"
        );
        let mut instructions = identity();
        instructions.model = member.model.clone();
        instructions.system_digest = "other".into();
        assert!(moves(&member, &instructions, true).unwrap());
        let mut generation = identity();
        generation.model = member.model.clone();
        generation.generation.effort = Some("high".into());
        assert!(moves(&member, &generation, true).unwrap());

        let without = step(None);
        assert!(!moves(&without, &before, true).unwrap(), "no boundary");
        let restart = step_on(Some(claimed(&boundary(vec![cold()]))), None);
        assert!(!moves(&restart, &before, true).unwrap(), "no member fact");
        let mut other_profile = identity();
        other_profile.profile = "another".into();
        assert!(!moves(&member, &other_profile, true).unwrap());
        let mut other_catalog = identity();
        other_catalog.catalog_digest = "another".into();
        assert!(!moves(&member, &other_catalog, true).unwrap());
    }

    // Given: a live session whose last turn is not a completed one confirmed for its copy (a
    // tool batch is open, or its copy was not vouched for)
    // When: a request names a member and the settings differ
    // Then: the request is refused before the session is touched, saying nothing was run again
    #[test]
    fn a_session_without_a_confirmed_completed_turn_does_not_move_to_a_member() {
        let error = moves(&on_member("m"), &identity(), false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cannot move to the next member in place")
                && error.contains("no tool was run again"),
            "{error}"
        );
    }

    // Given: every combination of the facts a boundary can declare (both restarts, a sealed
    //        wait with and without calls, a batch at each stop point or with none proven, the
    //        checkpoint, a member), in the order given and reversed
    // When: the boundary is read as the one a summary stages
    // Then: only a host compaction (alone or with a member switch), or a restart (with a sealed wait that
    //       names its calls, or none) and the checkpoint, is a summary boundary, and it names the
    //       checkpoint, the calls and the facts' kinds in order; every other combination is refused
    #[test]
    fn only_a_compaction_or_a_restart_with_its_checkpoint_is_a_summary_boundary() {
        let pool = [
            BoundaryFact::Planned(RestartFact::default()),
            BoundaryFact::Cold(RestartFact::default()),
            BoundaryFact::Seal {
                calls: vec!["toolu_1".into()],
            },
            BoundaryFact::Seal { calls: Vec::new() },
            BoundaryFact::CompletedBatch {
                calls: vec!["toolu_2".into()],
                stopped_at: crate::sdk_boundary::StopPoint::BeforeModelRequest,
            },
            BoundaryFact::CompletedBatch {
                calls: vec!["toolu_2".into()],
                stopped_at: crate::sdk_boundary::StopPoint::ToolsApplied,
            },
            BoundaryFact::CompletedBatch {
                calls: vec!["toolu_2".into()],
                stopped_at: crate::sdk_boundary::StopPoint::Unknown,
            },
            BoundaryFact::Compaction {
                checkpoint: "ckpt-1".into(),
            },
            BoundaryFact::Member { to: "m".into() },
            BoundaryFact::Restored(crate::sdk_boundary::RestoredFact::default()),
            BoundaryFact::Unactivated {
                restart: RestartFact {
                    old_build: Some("old".into()),
                    ..RestartFact::default()
                },
                evidence: Some("token".into()),
            },
        ];
        let mut accepted = 0;
        for mask in 1_u32..(1 << pool.len()) {
            let chosen: Vec<BoundaryFact> = pool
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) != 0)
                .map(|(_, fact)| fact.clone())
                .collect();
            for facts in [chosen.clone(), chosen.iter().rev().cloned().collect()] {
                let Ok(boundary) = SdkBoundary::new("b", "run-1", facts.clone()) else {
                    continue;
                };
                let has = |wanted: &dyn Fn(&BoundaryFact) -> bool| facts.iter().any(wanted);
                let unactivated = has(&|f| matches!(f, BoundaryFact::Unactivated { .. }));
                let restart = has(&|f| {
                    matches!(
                        f,
                        BoundaryFact::Planned(_)
                            | BoundaryFact::Cold(_)
                            | BoundaryFact::Unactivated { .. }
                    )
                });
                let sealed =
                    has(&|f| matches!(f, BoundaryFact::Seal { calls } if !calls.is_empty()));
                let compaction = has(&|f| matches!(f, BoundaryFact::Compaction { .. }));
                let member = has(&|f| matches!(f, BoundaryFact::Member { .. }));
                let empty_seal =
                    has(&|f| matches!(f, BoundaryFact::Seal { calls } if calls.is_empty()));
                let batch = has(&|f| matches!(f, BoundaryFact::CompletedBatch { .. }));
                let expected = compaction
                    && !empty_seal
                    && (restart || (!sealed && !batch))
                    && !(member && (restart || sealed || batch));
                let read = SummaryFacts::of(&boundary);
                assert_eq!(read.is_ok(), expected, "{facts:?}");
                if let Ok(read) = read {
                    accepted += 1;
                    assert_eq!(read.checkpoint, "ckpt-1");
                    assert_eq!(read.seal.is_some(), sealed);
                    assert_eq!(read.completed.is_some(), batch);
                    let stopped = |wanted: crate::sdk_boundary::StopPoint| {
                        has(&|f| {
                            matches!(
                                f,
                                BoundaryFact::CompletedBatch { stopped_at, .. }
                                    if *stopped_at == wanted
                            )
                        })
                    };
                    let applied = stopped(crate::sdk_boundary::StopPoint::ToolsApplied);
                    let unproven = stopped(crate::sdk_boundary::StopPoint::Unknown);
                    assert_eq!(
                        read.provenance.finding.as_deref(),
                        batch.then_some(if applied {
                            "completed_batch:tools_applied"
                        } else if unproven {
                            "completed_batch:unknown"
                        } else {
                            "completed_batch:before_model_request"
                        })
                    );
                    if unactivated && batch {
                        assert!(
                            applied || unproven,
                            "an unactivated batch is one stopped right after it, or unproven"
                        );
                    }
                    assert!(
                        !unproven || unactivated,
                        "an unproven batch is an unactivated restore's alone"
                    );
                    assert!(!(sealed && batch), "an open wait and a finished batch");
                    assert_eq!(read.restart_copy, restart && !sealed && !batch);
                    assert_eq!(read.catalog_only, unactivated);
                    assert_eq!(read.evidence, unactivated.then_some("token"));
                    assert_eq!(
                        read.provenance.old_build, None,
                        "an unactivated restore names its old build only once its record is judged"
                    );
                    assert_eq!(read.member, member.then_some("m"));
                    if sealed {
                        assert_eq!(read.seal, Some(&["toolu_1".to_owned()][..]));
                    }
                    if batch {
                        assert_eq!(
                            read.completed.map(|(calls, _)| calls),
                            Some(&["toolu_2".to_owned()][..])
                        );
                    }
                    let kinds: Vec<String> = facts
                        .iter()
                        .map(|fact| fact.kind().as_str().to_owned())
                        .collect();
                    assert_eq!(read.provenance.reasons, kinds);
                }
            }
        }
        // The compaction alone, the compaction with a member switch (7b), each restart with the
        // checkpoint, and each with its sealed wait or its finished batch (at either stop point)
        // too, and an unactivated restore with the checkpoint, alone or with the batch stopped
        // right after it was applied or with no stop point proven, each read in both orders.
        assert_eq!(accepted, 26);
    }

    // Given: a record, and restart facts that name an old build with and without the token of
    //        that record
    // When: the build that sent the record's catalog is read
    // Then: it is named only for the record whose token the evidence holds, and only when it is a
    //       build
    #[test]
    fn an_unactivated_summary_names_its_old_build_only_for_the_record_its_evidence_came_from() {
        let record = |digest: &str| -> store::Binding {
            serde_json::from_value(json!({
                "format": store::BINDING_FORMAT,
                "run_id": "run-1",
                "profile": "sdk",
                "account": "acct",
                "session_id": "s",
                "versions": {"protocol": 1, "sdk": "1", "claude_code": "1", "node": "1"},
                "model": "m",
                "system_digest": "sys",
                "catalog_digest": digest,
                "max_output_tokens": null,
                "effort": null,
                "host": {"messages": 2, "fingerprint": "f"},
                "sdk": null,
                "pending": [],
                "turns": 1,
                "holder": 0,
            }))
            .unwrap()
        };
        let binding = record("cat");
        let token = binding.token();
        let fact = |build: Option<&str>| RestartFact {
            old_build: build.map(str::to_owned),
            ..RestartFact::default()
        };
        assert_eq!(
            sent_build_of(Some(&fact(Some("build-a"))), Some(&token), &binding),
            Some("build-a".to_owned())
        );
        assert_eq!(
            sent_build_of(Some(&fact(Some("build-a"))), Some(&token), &record("other")),
            None,
            "the record changed since the evidence was read"
        );
        assert_eq!(
            sent_build_of(Some(&fact(Some("build-a"))), Some("other"), &binding),
            None
        );
        assert_eq!(
            sent_build_of(Some(&fact(Some("build-a"))), None, &binding),
            None
        );
        assert_eq!(sent_build_of(None, Some(&token), &binding), None);
        for build in [None, Some(""), Some("  ")] {
            assert_eq!(
                sent_build_of(Some(&fact(build)), Some(&token), &binding),
                None
            );
        }
    }

    // Given: the findings a boundary reports, with and without a tool catalog nothing proves
    // When: the finding a boundary records and the record a summary replaces are decided
    // Then: the catalog is named once, beside the restart's own finding or alone, and the
    //       record read is the catalog's only for a restore with no activation
    #[test]
    fn an_unproven_catalog_is_named_once_beside_the_restarts_finding() {
        use crate::sdk_boundary::{Finding, VersionField};
        assert_eq!(
            describe_finding(&Finding::CatalogChanged),
            "catalog_changed"
        );
        assert_eq!(
            beside_unproven_catalog(
                Some("catalog_changed".to_owned()),
                Some(&Finding::CatalogChanged)
            ),
            Some("catalog_changed".to_owned()),
            "the catalog's own finding is not repeated"
        );
        assert_eq!(
            beside_unproven_catalog(None, None).as_deref(),
            Some("catalog_changed"),
            "a sealed wait with another catalog"
        );
        for (recorded, found, expected) in [
            (
                "copy_missing",
                Finding::CopyMissing,
                "copy_missing+catalog_changed",
            ),
            (
                "version_difference:sdk",
                Finding::VersionDifference(vec![VersionField::Sdk]),
                "version_difference:sdk+catalog_changed",
            ),
            (
                "completed_batch:tools_applied",
                Finding::CompletedBatch,
                "completed_batch:tools_applied+catalog_changed",
            ),
        ] {
            assert_eq!(
                beside_unproven_catalog(Some(recorded.to_owned()), Some(&found)).as_deref(),
                Some(expected)
            );
        }
        let calls = vec!["toolu_1".to_owned()];
        assert!(matches!(
            Replaces::of(None, None, true, true),
            Replaces::ChangedCatalog
        ));
        assert!(matches!(
            Replaces::of(None, None, true, false),
            Replaces::UnreadableCopy
        ));
        assert!(matches!(
            Replaces::of(None, None, false, false),
            Replaces::Resumable
        ));
        assert!(matches!(
            Replaces::of(Some(calls.as_slice()), None, true, false),
            Replaces::SealedWait(_)
        ));
        assert!(matches!(
            Replaces::of(None, Some(calls.as_slice()), true, false),
            Replaces::CompletedBatch(_)
        ));
    }

    fn user_text(text: &str) -> crate::Message {
        crate::Message {
            role: crate::Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    fn assistant_text(text: &str) -> crate::Message {
        crate::Message {
            role: crate::Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// A record of one settled turn (two host messages) whose confirmed position and catalog have
    /// the form a real one is saved with; `edit` changes the JSON before it is read.
    fn copy_record(edit: impl FnOnce(&mut serde_json::Value)) -> store::Binding {
        let digest = |part: &str| convert::digest(&[part]);
        let mut value = json!({
            "format": store::BINDING_FORMAT,
            "run_id": "run-1",
            "profile": "sdk",
            "account": "acct",
            "session_id": "s",
            "versions": {"protocol": 1, "sdk": "1", "claude_code": "1", "node": "1"},
            "model": "m",
            "system_digest": "sys",
            "catalog_digest": digest("catalog"),
            "max_output_tokens": null,
            "effort": null,
            "host": {"messages": 2, "fingerprint": "f"},
            "sdk": {
                "assistant_messages": 1,
                "last_assistant_id": "msg_1",
                "fingerprint": digest("fingerprint"),
                "entries": 2,
                "last_blocks": 1,
                "opaque": digest("opaque"),
            },
            "pending": [],
            "turns": 1,
            "holder": 0,
        });
        edit(&mut value);
        serde_json::from_value(value).unwrap()
    }

    fn refusal_of(cause: store::Cause) -> store::Refusal {
        store::Refusal {
            reason: "reason".into(),
            recovery: "recovery",
            cause,
        }
    }

    // Given: the refusals of a copy that cannot be trusted, alone and beside a differing tool
    // catalog (proven by the restart, identifiable, or not identifiable), the other findings a
    // restart replaces a record for, and a history with the unsent input of the request
    // When: the restart's query and the stage ask for the finding through the one rule
    // Then: the four copy findings come out with the strings they record, only for a restart's own
    // summary and a record that holds nothing unfinished and a position of the form a copy is
    // written from; the findings of before are unchanged
    #[test]
    fn the_query_and_the_stage_name_one_finding_for_an_untrusted_copy() {
        use crate::sdk_boundary::{CopyFault, Finding, VersionField};
        let history = [user_text("hi"), assistant_text("hello"), user_text("next")];
        let before: Vec<&crate::Message> = history.iter().collect();
        let record = copy_record(|_| {});
        let current = convert::digest(&["current"]);
        let proven = RestartFact {
            old_build: Some("old".into()),
            new_build: Some("new".into()),
            old_catalog: Some("fp-old".into()),
            new_catalog: Some("fp-new".into()),
            old_effective: Some(record.catalog_digest.clone()),
            new_effective: Some(current.clone()),
        };
        let find = |cause: store::Cause,
                    binding: &store::Binding,
                    before: &[&crate::Message],
                    restart: Option<&RestartFact>,
                    catalog: &str,
                    entry: bool| {
            restart_copy_finding(&refusal_of(cause), binding, before, restart, catalog, entry)
        };
        let faults = [
            (
                store::Cause::CopyUnreadable,
                CopyFault::Unreadable,
                "copy_unreadable",
            ),
            (
                store::Cause::TailMissing,
                CopyFault::TailMissing,
                "copy_tail_missing",
            ),
            (
                store::Cause::ContentAltered,
                CopyFault::ContentAltered,
                "copy_content_altered",
            ),
            (
                store::Cause::OpaqueMismatch,
                CopyFault::OpaqueMismatch,
                "copy_opaque_mismatch",
            ),
        ];
        for (cause, fault, recorded) in faults {
            let expected = Some(Finding::CopyDiverged(fault));
            assert_eq!(describe_finding(&Finding::CopyDiverged(fault)), recorded);
            // The same catalog, as the stage and the query both see it.
            assert_eq!(
                find(
                    cause.clone(),
                    &record,
                    &before,
                    None,
                    &record.catalog_digest,
                    true
                ),
                expected
            );
            assert_eq!(
                find(
                    cause.clone(),
                    &record,
                    &before,
                    None,
                    &record.catalog_digest,
                    false
                ),
                None,
                "not a restart's own summary"
            );
            let beside = |catalog_cause: store::Cause| {
                store::Cause::Composite(vec![catalog_cause, cause.clone()])
            };
            // A differing catalog the restart proves, one the record identifies, and one it does
            // not (the stored digest cannot be told from any catalog).
            let composite = beside(store::Cause::CatalogChanged);
            assert_eq!(
                find(
                    composite.clone(),
                    &record,
                    &before,
                    Some(&proven),
                    &current,
                    true
                ),
                expected,
                "proven"
            );
            assert_eq!(
                find(composite.clone(), &record, &before, None, &current, true),
                expected,
                "identifiable"
            );
            let unidentifiable = copy_record(|v| v["catalog_digest"] = json!("not-a-digest"));
            assert_eq!(
                find(
                    composite.clone(),
                    &unidentifiable,
                    &before,
                    None,
                    &current,
                    true
                ),
                None
            );
            // A proof does not make a malformed saved digest well formed.
            let proof_of_malformed = RestartFact {
                old_build: Some("old".into()),
                new_build: Some("new".into()),
                old_catalog: Some("fp-old".into()),
                new_catalog: Some("fp-new".into()),
                old_effective: Some("not-a-digest".into()),
                new_effective: Some(current.clone()),
            };
            assert_eq!(
                find(
                    composite,
                    &unidentifiable,
                    &before,
                    Some(&proof_of_malformed),
                    &current,
                    true
                ),
                None
            );
            assert_eq!(
                find(
                    store::Cause::Composite(vec![store::Cause::AccountChanged, cause.clone()]),
                    &record,
                    &before,
                    None,
                    &record.catalog_digest,
                    true
                ),
                None
            );
        }
        // The findings of before are the same through the one rule.
        let candidate = |reason: store::Reason, catalog_changed| {
            store::Cause::Candidate(store::Candidate {
                reason,
                catalog_changed,
            })
        };
        let same = &record.catalog_digest;
        for entry in [false, true] {
            assert_eq!(
                find(
                    candidate(store::Reason::CopyMissing, false),
                    &record,
                    &before,
                    None,
                    same,
                    entry
                ),
                Some(Finding::CopyMissing)
            );
            let fields = vec![VersionField::Sdk];
            assert_eq!(
                find(
                    candidate(store::Reason::VersionDifference(fields.clone()), false),
                    &record,
                    &before,
                    None,
                    same,
                    entry
                ),
                Some(Finding::VersionDifference(fields))
            );
            assert_eq!(
                find(
                    store::Cause::CatalogChanged,
                    &record,
                    &before,
                    None,
                    &current,
                    entry
                ),
                Some(Finding::CatalogChanged)
            );
            assert_eq!(
                find(
                    store::Cause::CatalogChanged,
                    &record,
                    &before,
                    Some(&proven),
                    &current,
                    entry
                ),
                None,
                "a proven change resumes the same session"
            );
            // A copy that is longer than the confirmed position, and another writer's version
            // beside any copy difference, stay refusals.
            for cause in [
                store::Cause::TailAppended,
                store::Cause::Composite(vec![
                    candidate(store::Reason::VersionDifference(Vec::new()), false),
                    store::Cause::ContentAltered,
                ]),
            ] {
                assert_eq!(find(cause, &record, &before, None, same, entry), None);
            }
        }
        for (what, edit) in [
            (
                "fingerprint",
                json!({"sdk": {"fingerprint": "not-a-digest"}}),
            ),
            ("opaque", json!({"sdk": {"opaque": "not-a-digest"}})),
            ("last id", json!({"sdk": {"last_assistant_id": ""}})),
            (
                "assistant messages",
                json!({"sdk": {"assistant_messages": 0}}),
            ),
            ("entries", json!({"sdk": {"entries": 0}})),
            ("no position", json!({"sdk": null})),
            ("in flight", json!({"in_flight": {"turn": 1}})),
            ("unanswered call", json!({"pending": ["toolu_1"]})),
        ] {
            let broken = copy_record(|v| {
                for (key, patch) in edit.as_object().unwrap() {
                    match patch.as_object() {
                        Some(fields) if !v[key].is_null() => {
                            for (field, value) in fields {
                                v[key][field] = value.clone();
                            }
                        }
                        _ => v[key] = patch.clone(),
                    }
                }
            });
            assert_eq!(
                find(
                    store::Cause::ContentAltered,
                    &broken,
                    &before,
                    None,
                    &broken.catalog_digest,
                    true
                ),
                None,
                "{what}"
            );
        }
    }

    // Given: a history of the two messages the record holds and the unsent input after them in
    // each form (none, one of text, one of text and an image, two, one that is not user input,
    // one the conversion refuses), and positions of the record that no history has
    // When: the unsent input is asked for
    // Then: exactly one user message the conversion carries is accepted; any other count, role or
    // a position past the history (up to the largest) is refused without a panic
    #[test]
    fn exactly_one_unsent_user_input_after_the_confirmed_position_is_what_a_copy_summary_carries() {
        let held = [user_text("hi"), assistant_text("hello")];
        let with =
            |after: Vec<crate::Message>| held.iter().cloned().chain(after).collect::<Vec<_>>();
        let image = crate::Message {
            role: crate::Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "look".into(),
                },
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==".into(),
                },
            ],
        };
        let result_only = crate::Message {
            role: crate::Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "toolu_unknown".into(),
                content: vec![crate::ToolResultContent::Text { text: "x".into() }],
                is_error: false,
            }],
        };
        let ask = |history: Vec<crate::Message>, held: usize| {
            let before: Vec<&crate::Message> = history.iter().collect();
            one_unsent_input(&before, held)
        };
        assert!(ask(with(vec![user_text("next")]), 2));
        assert!(ask(with(vec![image]), 2));
        assert!(!ask(with(Vec::new()), 2), "no unsent input");
        assert!(!ask(with(vec![user_text("a"), user_text("b")]), 2));
        assert!(
            !ask(with(vec![assistant_text("again")]), 2),
            "not user input"
        );
        assert!(!ask(with(vec![result_only]), 2), "no call to answer");
        for held in [4, 100, usize::MAX - 1, usize::MAX] {
            assert!(!ask(with(vec![user_text("next")]), held), "{held}");
        }
    }

    #[tokio::test]
    async fn a_declared_request_is_refused_before_a_session_is_touched() {
        let mut declared = request("agent", json!([{"type": "text", "text": "hi"}]));
        declared.tools.push(crate::message::video::declaration());
        let error = client()
            .send(&ProviderAuth::new(""), &declared)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            ProviderError::Request("video_read: declaration_unsupported".into())
        );
    }

    fn facts(origin: Origin, input: InputKind, position: Position) -> HoldFacts {
        HoldFacts {
            origin,
            input,
            position,
            streak: if input == InputKind::Release { 1 } else { 0 },
            catalog_change: false,
            boundary_unacked: false,
            pinned: true,
        }
    }

    // Given: every origin, input and position a request can have
    // When: the host judges whether a batch outside the catalog may be held
    // Then: exactly the combinations of the design may, and the live turn after a confirmed
    // position is as it was before this change.
    #[test]
    fn a_batch_outside_the_catalog_is_held_only_where_the_design_says() {
        use InputKind::{Release, Results, Turn};
        use Origin::{Boundary, Fresh, Live, Moved, Resumed};
        use Position::{Confirmed, Empty};
        let holds = |origin, input, position| facts(origin, input, position).blocks().is_empty();
        let allowed = [
            (Live, Turn, Confirmed),
            (Live, Results, Position::None),
            (Live, Release, Position::None),
            (Fresh, Turn, Empty),
            (Fresh, Turn, Confirmed),
            (Resumed, Turn, Confirmed),
            (Moved, Turn, Confirmed),
            (Boundary, Turn, Empty),
            (Boundary, Turn, Confirmed),
        ];
        for origin in [Live, Fresh, Resumed, Moved, Boundary] {
            for input in [Turn, Results, Release] {
                for position in [Confirmed, Empty, Position::None] {
                    let expected = allowed.contains(&(origin, input, position))
                        || (origin == Live && matches!(input, Results | Release));
                    assert_eq!(
                        holds(origin, input, position),
                        expected,
                        "{origin:?} {input:?} {position:?}"
                    );
                }
            }
        }
        // The old condition for the live turn: a confirmed position and the verified build.
        for (position, pinned) in [
            (Confirmed, true),
            (Confirmed, false),
            (Empty, true),
            (Position::None, true),
        ] {
            let mut live = facts(Live, Turn, position);
            live.pinned = pinned;
            let old = position == Confirmed && pinned;
            assert_eq!(live.blocks().is_empty(), old);
        }
    }

    // Given: a catalog change, an unconfirmed boundary answer, an unverified build or the third
    // batch in a row
    // When: the batch is judged
    // Then: it is not held, every reason is named in priority order, and a recorded catalog change
    // does not matter to a live session.
    #[test]
    fn what_stands_in_the_way_is_named_in_priority_order() {
        let mut every = facts(Origin::Resumed, InputKind::Release, Position::Confirmed);
        every.pinned = false;
        every.catalog_change = true;
        every.boundary_unacked = true;
        every.streak = MAX_RELEASES_IN_ROW;
        assert_eq!(
            every.blocks(),
            [
                HoldBlock::UnverifiedBuild,
                HoldBlock::CatalogChange,
                HoldBlock::BoundaryUnconfirmed,
                HoldBlock::NoConfirmedPosition,
                HoldBlock::ConsecutiveLimit,
            ]
        );
        let mut change = facts(Origin::Boundary, InputKind::Turn, Position::Empty);
        change.catalog_change = true;
        assert_eq!(change.blocks(), [HoldBlock::CatalogChange]);
        change.origin = Origin::Live;
        change.position = Position::Confirmed;
        assert!(change.blocks().is_empty(), "a live session ignores it");
        let mut unacked = facts(Origin::Live, InputKind::Turn, Position::Confirmed);
        unacked.boundary_unacked = true;
        assert_eq!(unacked.blocks(), [HoldBlock::BoundaryUnconfirmed]);
        let mut row = facts(Origin::Live, InputKind::Release, Position::None);
        assert!(row.blocks().is_empty(), "the second batch is held");
        assert_eq!(row.next_streak(), 2);
        row.streak = 2;
        assert_eq!(row.blocks(), [HoldBlock::ConsecutiveLimit]);
        assert_eq!(
            facts(Origin::Live, InputKind::Results, Position::None).next_streak(),
            1
        );
    }

    // Given: how a session came to serve the request
    // When: its origin is read
    // Then: a boundary's first request wins, then a move, and a session this process started from
    // nothing is fresh only when it has taken no request.
    #[test]
    fn the_origin_of_a_session_follows_how_it_was_opened() {
        assert_eq!(origin_of(Opened::Taken, false, false), Origin::Live);
        assert_eq!(origin_of(Opened::Taken, true, false), Origin::Boundary);
        assert_eq!(origin_of(Opened::Started, true, true), Origin::Boundary);
        assert_eq!(origin_of(Opened::Moved, false, false), Origin::Moved);
        assert_eq!(origin_of(Opened::Started, false, true), Origin::Fresh);
        assert_eq!(origin_of(Opened::Started, false, false), Origin::Resumed);
        assert_eq!(origin_of(Opened::Taken, false, true), Origin::Live);
    }

    fn transition(
        method: store::Method,
        old_catalog: Option<&str>,
        old_digest: &str,
        new_digest: &str,
    ) -> store::Transition {
        store::Transition {
            boundary_id: "b".into(),
            method,
            reasons: Vec::new(),
            old_build: None,
            new_build: None,
            old_catalog: old_catalog.map(str::to_owned),
            new_catalog: None,
            old_catalog_digest: old_digest.into(),
            new_catalog_digest: new_digest.into(),
            session_id: "s".into(),
            host_messages: 0,
            sdk_entries: None,
            member: None,
            old_model: None,
            new_model: None,
            old_system_digest: None,
            new_system_digest: None,
            replaced: None,
            checkpoint: None,
            finding: None,
        }
    }

    // Given: the transitions a session can be opened across
    // When: they are read for a catalog change
    // Then: a current-catalog resume and a host summary that names or differs in its catalog are
    // changes; a member switch and a summary of the same catalog are not.
    #[test]
    fn only_a_recorded_catalog_difference_is_a_catalog_change() {
        use store::Method::{HostSummary, ResumeCurrentCatalog, ResumeNewMember};
        assert!(catalog_changed(&transition(
            ResumeCurrentCatalog,
            None,
            "c",
            "c"
        )));
        assert!(!catalog_changed(&transition(
            ResumeNewMember,
            None,
            "c",
            "d"
        )));
        assert!(!catalog_changed(&transition(HostSummary, None, "c", "c")));
        assert!(!catalog_changed(&transition(HostSummary, None, "", "c")));
        assert!(catalog_changed(&transition(HostSummary, None, "c", "d")));
        assert!(catalog_changed(&transition(
            HostSummary,
            Some("x"),
            "c",
            "c"
        )));
    }

    fn foreign_call(name: &str) -> convert::ForeignCall {
        convert::ForeignCall {
            id: "toolu_secret_id".into(),
            name: name.into(),
            input: json!({"path": "/secret/input"}),
        }
    }

    fn tool(name: &str) -> crate::ToolSpec {
        crate::ToolSpec {
            name: name.into(),
            description: String::new(),
            description_overridden: false,
            codex_nullable_closed_v1: false,
            input_schema: json!({"type": "object"}),
        }
    }

    // Given: names of every kind, a credential-shaped name, a non-ASCII name and a long one
    // When: they are classified and sanitised for a diagnostic
    // Then: each class is as named, nothing outside `[A-Za-z0-9_.:-]` survives, a credential is
    // hidden, the cuts are marked, and no input or call ID is in the line.
    #[test]
    fn names_are_classified_and_sanitised() {
        let tools = [tool("GetTask"), tool("read_file")];
        for (name, class) in [
            ("Bash", "builtin"),
            ("mcp__evorch__Nope", "host_ns"),
            ("GetTask", "bare_catalog"),
            ("gettask", "case_variant"),
            ("mcp__other__x", "other_mcp"),
            ("Unknown", "bare"),
        ] {
            assert_eq!(name_class(name, &tools), class, "{name}");
        }
        let credential = format!("sk-{}", "Ab9xQ".repeat(6));
        assert_eq!(safe_name(&credential), "[redacted]");
        assert_eq!(safe_name("日本語 tool/x"), "????tool?x");
        let long = "a".repeat(200);
        assert_eq!(safe_name(&long).len(), DIAGNOSTIC_NAME_BYTES);
        assert!(safe_name(&long).ends_with('~'));
        assert_eq!(terminal_name(&long).chars().count(), TERMINAL_NAME_CHARS);
        assert!(terminal_name(&long).ends_with('~'));
        assert_eq!(terminal_name("GetTask"), "GetTask");

        let policy = ForeignPolicy {
            facts: facts(Origin::Fresh, InputKind::Turn, Position::Empty),
            catalog_digest: "0123456789abcdef",
            bus: None,
        };
        let calls = [
            foreign_call("GetTask"),
            foreign_call(&credential),
            foreign_call("日本語"),
        ];
        let line = foreign_detail("held", &policy, &[], &calls, &tools);
        assert_eq!(
            line,
            "outcome=held reason=none origin=fresh input=turn position=empty streak=1 build=pinned \
             catalog=0123456789ab tools=2 calls=3 call1=bare_catalog:GetTask \
             call2=bare:[redacted] call3=bare:???"
        );
        for secret in ["toolu_secret_id", "/secret/input", credential.as_str()] {
            assert!(!line.contains(secret), "{line}");
        }
        let many: Vec<_> = (0..12).map(|n| foreign_call(&format!("t{n}"))).collect();
        let line = foreign_detail(
            "refused",
            &policy,
            &[HoldBlock::ConsecutiveLimit],
            &many,
            &tools,
        );
        assert!(line.contains("reason=consecutive_limit"), "{line}");
        assert!(line.contains(" call8=bare:t7 more=4"), "{line}");
        assert!(!line.contains("call9="), "{line}");
    }

    // Given: a batch of a host call and more calls outside the catalog than a diagnostic names,
    // one of them with a long name, and a batch refused for its shape only
    // When: the run's step is built
    // Then: both are refused with the text of before; only the mixed one is told to the bus,
    // once, with the bounded names outside the catalog and no host call, input or ID
    #[test]
    fn a_refused_mixed_batch_names_only_its_calls_outside_the_catalog() {
        let bus = EventBus::new(16);
        let mut events = bus.subscribe();
        let policy = ForeignPolicy {
            facts: facts(Origin::Live, InputKind::Turn, Position::Confirmed),
            catalog_digest: "0123456789abcdef",
            bus: Some(&bus),
        };
        let tools = [tool("read")];
        let call = |id: &str, name: &str| {
            json!({"type": "tool_use", "id": id, "name": name,
                   "input": {"path": "/secret/input"}})
        };
        let refused = |content: &[serde_json::Value]| {
            step_of_answer(
                "run-1",
                content,
                Some("tool_use"),
                &json!({}),
                &tools,
                &policy,
            )
            .expect_err("refused")
            .to_string()
        };

        let long = "n".repeat(200);
        let mut mixed = vec![
            call("toolu_0", "mcp__evorch__read"),
            call("toolu_1", "Bash"),
            call("toolu_2", &long),
        ];
        mixed.extend((3..11).map(|n| call(&format!("toolu_{n}"), &format!("t{n}"))));
        assert_eq!(
            refused(&mixed),
            "request failed: Claude Agent SDK backend: a tool batch mixes calls of the host \
             catalog with calls outside it"
        );
        let shape = refused(&[call("toolu_1", "Bash"), call("toolu_1", "Task")]);
        assert!(shape.contains("not of the shape"), "{shape}");

        let details: Vec<String> = events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                event_bus::EventKind::Diagnostic(diagnostic) => {
                    assert_eq!(
                        diagnostic.code,
                        event_bus::event::diagnostic_codes::PROVIDER_TOOL_OUTSIDE_CATALOG
                    );
                    assert_eq!(diagnostic.run_id.as_deref(), Some("run-1"));
                    Some(diagnostic.detail)
                }
                _ => None,
            })
            .collect();
        let cut = format!("{}~", "n".repeat(DIAGNOSTIC_NAME_BYTES - 1));
        assert_eq!(
            details,
            [format!(
                "outcome=refused reason=mixed_batch origin=live input=turn position=confirmed \
                 streak=0 build=pinned catalog=0123456789ab tools=1 calls=10 \
                 call1=builtin:Bash call2=bare:{cut} call3=bare:t3 call4=bare:t4 \
                 call5=bare:t5 call6=bare:t6 call7=bare:t7 call8=bare:t8 more=2"
            )]
        );
    }

    /// The text the run ends with for a provider error, as the runtime composes it for one
    /// failed attempt: the fixed prefix, the profile and the model, then the error's display.
    fn composed(profile: usize, model: usize, error: &ProviderError) -> String {
        format!(
            "モデル呼び出しに失敗しました: profile={} model={}: {error}",
            "p".repeat(profile),
            "m".repeat(model)
        )
    }

    // Given: batches of one, eight and 1,200 calls with 64-character names, for every reason
    // When: the run's terminal reason is built, also through the first request of a boundary
    // Then: the provider's text keeps the reason before the names and the first name within 160
    // characters, the display within 202 (366 for a boundary with a 40-character checkpoint), and
    // the whole composed text within 500 characters under the premises of the design.
    #[test]
    fn the_provider_message_keeps_reason_and_a_name_within_its_budget() {
        let key = intent::IntentKey::of(&"c".repeat(40), &[], &[]);
        let boundary = Unknown::FirstRequest {
            checkpoint: key.checkpoint.clone(),
        };
        let all = [
            HoldBlock::UnverifiedBuild,
            HoldBlock::CatalogChange,
            HoldBlock::BoundaryUnconfirmed,
            HoldBlock::NoConfirmedPosition,
            HoldBlock::ConsecutiveLimit,
        ];
        assert_eq!(OUTSIDE_CATALOG.len(), 86);
        for count in [1_usize, 8, 1200] {
            for block in all {
                let calls: Vec<_> = (0..count)
                    .map(|n| foreign_call(&format!("{n:0>64}")))
                    .collect();
                let error = outside_catalog_error(&[block, HoldBlock::ConsecutiveLimit], &calls);
                let shown = error.to_string();
                let message = shown
                    .strip_prefix("request failed: Claude Agent SDK backend: ")
                    .expect("the display prefix");
                assert!(message.chars().count() <= 160, "{message}");
                assert_eq!(shown.chars().count(), 42 + message.chars().count());
                assert!(shown.chars().count() <= 202, "{shown}");
                let reason = message.find(&format!("reason={}", block.code())).unwrap();
                let names = message.find("calls=").unwrap();
                assert!(reason < names, "{message}");
                let first = terminal_name(&calls[0].name);
                let first = if message.contains(&first) {
                    first
                } else {
                    // A very long omitted count shortens the first name once more.
                    first.chars().take(20).collect()
                };
                assert!(message.contains(&first), "{message}");
                if count > 1 {
                    let tail = message.split("calls=").nth(1).unwrap();
                    assert!(tail.contains(" more)"), "{message}");
                }
                // Through the first request of a boundary: the unknown-outcome wrapper.
                let wrapped = unknown_outcome::convert(error, &boundary).to_string();
                assert!(wrapped.chars().count() <= 366, "{wrapped}");
                assert!(
                    wrapped.contains("[sdk_outcome_unknown: first_request]"),
                    "{wrapped}"
                );
                let whole = composed(
                    50,
                    51,
                    &unknown_outcome::convert(outside_catalog_error(&[block], &calls), &boundary),
                );
                assert!(
                    whole.chars().count() <= 500,
                    "{} {whole}",
                    whole.chars().count()
                );
                assert!(
                    whole.contains(block.code()) && whole.contains(&first),
                    "{whole}"
                );
                // An ordinary request of unknown outcome keeps the same reason and name.
                let results = composed(
                    116,
                    116,
                    &unknown_outcome::convert(
                        outside_catalog_error(&[block], &calls),
                        &Unknown::Results,
                    ),
                );
                assert!(
                    results.chars().count() <= 500,
                    "{} {results}",
                    results.chars().count()
                );
                assert!(
                    results.contains(block.code())
                        && results.contains(&first)
                        && results.contains("[sdk_outcome_unknown: results]"),
                    "{results}"
                );
                let plain = composed(116, 116, &outside_catalog_error(&[block], &calls));
                assert!(
                    plain.chars().count() <= 500,
                    "{} {plain}",
                    plain.chars().count()
                );
                assert!(
                    plain.contains(block.code()) && plain.contains(&first),
                    "{plain}"
                );
            }
        }
    }

    fn io_failure() -> BridgeError {
        BridgeError::Protocol(protocol::ProtocolError::Io(std::io::Error::other("pipe")))
    }

    // Given: the failures of the write of an ordinary request's input
    // When: they are classified
    // Then: only a failure of the pipe is of unknown outcome; a refusal before anything was
    // written stays as it is; the first request of a boundary is unknown whatever failed
    #[test]
    fn only_a_write_io_failure_leaves_an_ordinary_write_unknown() {
        for (kind, unknown) in [
            (InputKind::Turn, Unknown::Turn),
            (InputKind::Results, Unknown::Results),
        ] {
            let failure = write_failure(None, kind, io_failure());
            assert_eq!(failure.unknown, Some(unknown));
            assert!(failure.rejection.is_none() && !failure.api_refused);
            let refusals = || {
                [
                    BridgeError::Protocol(protocol::ProtocolError::StreamTooLarge {
                        bytes: 1,
                        blocks: 1,
                    }),
                    BridgeError::Protocol(protocol::ProtocolError::InvalidStream("x".to_owned())),
                    BridgeError::Auth(
                        crate::provider::claude_agent_sdk::AuthRefusal::CredentialGenerationChanged,
                    ),
                    BridgeError::Retired,
                ]
            };
            for (refused, as_today) in refusals().into_iter().zip(refusals()) {
                let failure = write_failure(None, kind, refused);
                assert_eq!(failure.unknown, None);
                assert_eq!(failure.error, bridge_error(as_today));
            }
        }
        let key = intent::IntentKey::of("ckpt", &[], &[]);
        for refused in [BridgeError::Retired, io_failure()] {
            let failure = write_failure(Some(&key), InputKind::Turn, refused);
            assert_eq!(
                failure.unknown,
                Some(Unknown::FirstRequest {
                    checkpoint: "ckpt".to_owned()
                })
            );
        }
    }

    // Given: failed steps with and without a confirmed refusal
    // When: the failure of a written request is marked
    // Then: a confirmed refusal (a rejection, the API's own refusal) is never marked, anything
    // else is, and the first request of a boundary keeps its checkpoint
    #[test]
    fn confirmed_refusals_are_never_marked_unknown() {
        let failure = |rejection, api_refused, unknown| StepFailure {
            error: unavailable("x"),
            rejection,
            api_refused,
            unknown,
            keep: None,
        };
        for refused in [
            failure(Some(Rejection::RateLimited), false, None),
            failure(Some(Rejection::BeforeSend), false, None),
            failure(None, true, None),
        ] {
            assert_eq!(mark_unknown(refused, InputKind::Turn).unknown, None);
        }
        assert_eq!(
            mark_unknown(failure(None, false, None), InputKind::Results).unknown,
            Some(Unknown::Results)
        );
        let boundary = Unknown::FirstRequest {
            checkpoint: "ckpt".to_owned(),
        };
        assert_eq!(
            mark_unknown(
                failure(None, false, Some(boundary.clone())),
                InputKind::Turn
            )
            .unknown,
            Some(boundary)
        );
    }
}
