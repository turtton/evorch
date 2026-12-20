use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use config::IssueSubmissionMode;
use issue_report::IssueDraftInput;
use secret_guard::SecretRedactor;
use sha2::{Digest, Sha256};
use storage::{
    Database, StorageHandle,
    improvement::{ImprovementObservation, ImprovementStatus},
    issue_submissions::{
        self as ledger, DraftBinding, DraftMode, DraftState, Finish, MANUAL_PRODUCER,
        ManualBinding, NotSentReason, SETUP_PRODUCER, SetupBinding, SetupProof,
    },
};
use workbench_authority::{IngressContext, VerifiedConnection};
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    events::UiEvent,
    ids::{OperationId, ProjectId},
    namespaces::improvement::{
        ImprovementEvent,
        submission::{
            ConfirmIssueSubmission, GetIssueSubmission, GhState, IssuePreview, IssueReporting,
            IssueReportingStatus, PrepareManualIssue, PrepareSetupIssue, REPORT_SCOPE_ID,
            ReportImprovement, ReportingMode, ResolutionDecision, ResolutionTarget,
            ResolveIssueSubmission, SubmissionState, SubmissionView,
        },
    },
};

use super::{
    gh::{self, Runner},
    render,
    setup::{SetupGrant, SetupSource},
};
use crate::{
    areas::{
        AreaHandles, AreaTasks, StopSignal,
        diagnostics::read_ops::{SlugOf, runtime_slug},
    },
    bootstrap::restart::HostCommandPermit,
    projection::ProjectionSource,
    queries::error,
};

const RETAIN_TRANSIENT: usize = 128;
/// A backstop for a `gh` check that never answers; whether the check worked is decided by what
/// `gh` said, never by this limit.
const STATUS_SAFETY_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Clone)]
pub(crate) struct IssueSubmission(Arc<Shared>);

struct Shared {
    config_dir: PathBuf,
    collector_enabled: bool,
    database: PathBuf,
    storage: StorageHandle,
    slug: SlugOf,
    redactor: SecretRedactor,
    version: String,
    epoch: String,
    runner: Arc<dyn Runner>,
    tasks: AreaTasks,
    projection: ProjectionSource,
    transient: Mutex<Transient>,
    active: Mutex<HashSet<String>>,
    gh_status: Mutex<GhCache>,
    /// Whether an executable `gh` is on the `PATH`; a seam so a test does not depend on the machine.
    gh_on_path: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// What the last `gh` check found, and whether one is running.
struct GhCache {
    state: GhState,
    running: bool,
}

impl Default for GhCache {
    fn default() -> Self {
        Self {
            state: GhState::NotChecked,
            running: false,
        }
    }
}

#[derive(Default)]
struct Transient {
    by_ref: HashMap<OperationId, LocalView>,
    finished: VecDeque<OperationId>,
}

struct LocalView {
    scope: ledger::IssueScope,
    /// The fingerprint of the free-text request that owns this reference, if it is one.
    request: Option<String>,
    /// None while a worker owns preparation or confirmation.
    result: Option<Result<SubmissionState, WorkbenchError>>,
}

#[derive(Clone)]
pub struct VerifiedLocal(VerifiedConnection);

impl VerifiedLocal {
    pub(crate) fn is_live(&self) -> bool {
        self.0.matches(self.0.epoch())
    }

    pub(crate) fn connection(&self) -> &VerifiedConnection {
        &self.0
    }
}

pub fn verified_local(context: &IngressContext) -> Option<VerifiedLocal> {
    context.authorize().ok()?;
    if !context.authority().is_verified_local() {
        return None;
    }
    context.authority().connection().map(VerifiedLocal)
}

fn require_live(actor: Option<VerifiedLocal>) -> Result<VerifiedLocal, WorkbenchError> {
    actor.filter(live).ok_or_else(|| {
        error(
            ErrorCode::PermissionDenied,
            "GitHub issue reporting requires a verified local human",
        )
    })
}

fn live(actor: &VerifiedLocal) -> bool {
    actor.is_live()
}

fn scope(actor: &VerifiedLocal, project: &ProjectId) -> ledger::IssueScope {
    // The verified local identity (UID or Windows SID) is the principal.
    // ProjectId narrows the lookup within that identity.
    ledger::IssueScope {
        principal_method: actor.0.principal().method().into(),
        principal_subject: actor.0.principal().subject().into(),
        project: project.as_str().into(),
    }
}

impl IssueSubmission {
    pub(crate) fn new(handles: &AreaHandles) -> Result<Self, WorkbenchError> {
        let owned: Arc<dyn Runner> = Arc::new(gh::OwnedRunner {
            ledger: handles.spawn_ledger.clone(),
            #[cfg(not(windows))]
            cwd: handles.config_dir.clone(),
        });
        #[cfg(test)]
        let owned = super::runner_seam::injected().unwrap_or(owned);
        Ok(Self(Arc::new(Shared {
            config_dir: handles.config_dir.clone(),
            collector_enabled: handles.config.self_improvement.enabled,
            database: handles.database.clone(),
            storage: handles.storage.clone(),
            slug: runtime_slug(handles.runtime.clone()),
            redactor: SecretRedactor::from_env(),
            version: render::version(),
            epoch: uuid::Uuid::new_v4().to_string(),
            runner: owned,
            tasks: handles.tasks.clone(),
            projection: handles.source("improvement")?,
            transient: Mutex::new(Transient::default()),
            active: Mutex::new(HashSet::new()),
            gh_status: Mutex::new(GhCache::default()),
            gh_on_path: Arc::new(gh::gh_on_path),
        })))
    }

    pub(crate) fn reporting(&self) -> Option<IssueReporting> {
        self.0.reporting().ok()
    }

    /// The setup reporting settings as they would be applied to a setup report.
    pub(crate) fn setup_reporting(&self) -> Option<IssueReporting> {
        self.0.setup_settings().ok()
    }

    pub(crate) fn report(
        &self,
        report: ReportImprovement,
        root: PathBuf,
        actor: Option<VerifiedLocal>,
        permit: HostCommandPermit,
    ) -> Result<SubmissionView, WorkbenchError> {
        let actor = require_live(actor)?;
        refuse_setup_scope(&report.project)?;
        let scope = scope(&actor, &report.project);
        // Re-use the opaque operation ID as the reference. A reconnect can ask
        // for status even if it lost the initial command reply. Quoting this
        // ID never grants authority, and replay never starts another send.
        let draft_ref = report.operation_id.clone();
        if let Some(view) = self.lookup(&scope, &draft_ref, None, None)? {
            return Ok(view);
        }
        self.start(
            scope.clone(),
            draft_ref.clone(),
            None,
            permit,
            move |shared, _stop| async move {
                blocking(move || shared.prepare(&scope, &draft_ref, &report, &root)).await?
            },
        )
    }

    /// Prepare a setup report. It can only save a draft that waits for a human
    /// confirmation: nothing here reaches `send`, whatever the configured mode.
    pub(crate) fn prepare_only(
        &self,
        prepare: PrepareSetupIssue,
        actor: Option<VerifiedLocal>,
        source: Arc<dyn SetupSource>,
        permit: HostCommandPermit,
    ) -> Result<SubmissionView, WorkbenchError> {
        let actor = require_live(actor)?;
        let scope = scope(&actor, &crate::setup::project());
        let draft_ref = prepare.operation_id.clone();
        // Authorize the quoted summary before anything about the ref is shown.
        let grant = source.grant(actor.connection(), &prepare.summary_ref)?;
        if let Some(stored) = self.0.load(&scope, &draft_ref)? {
            let same_request = stored.draft.as_ref().is_none_or(|draft| {
                matches!(&draft.snapshot.binding, DraftBinding::Setup(binding)
                    if binding.summary_ref == prepare.summary_ref.as_str()
                        && binding.settings_digest == prepare.expected_settings)
            });
            if !same_request {
                return Err(error(
                    ErrorCode::Conflict,
                    "This operation ID was already used for a different setup report",
                ));
            }
        }
        if let Some(view) = self.lookup(&scope, &draft_ref, Some((&source, &actor)), None)? {
            return Ok(view);
        }
        let expected = prepare.expected_settings;
        self.start(
            scope.clone(),
            draft_ref.clone(),
            None,
            permit,
            move |shared, _stop| async move {
                blocking(move || shared.prepare_setup(&scope, &draft_ref, &expected, grant)).await?
            },
        )
    }

    /// Prepare a report the person wrote. Like a setup report it only saves a draft that waits
    /// for a confirmation. It lives in its own scope, so it needs no project and no
    /// assistant workspace, and the reference may be quoted only with the same content.
    pub(crate) fn prepare_manual(
        &self,
        prepare: PrepareManualIssue,
        actor: Option<VerifiedLocal>,
        source: Arc<dyn SetupSource>,
        permit: HostCommandPermit,
    ) -> Result<SubmissionView, WorkbenchError> {
        let actor = require_live(actor)?;
        let scope = scope(&actor, &report_scope());
        let draft_ref = prepare.operation_id.clone();
        let request = digest(&(
            "manual",
            &prepare.title,
            &prepare.body,
            prepare.include_environment,
            prepare.setup_summary.as_ref().map(OperationId::as_str),
            &prepare.expected_settings,
        ));
        if let Some(view) = self.lookup(&scope, &draft_ref, None, Some(&request))? {
            return Ok(view);
        }
        // The summary is read only for a request that is new: a replay never needs it.
        let summary = prepare
            .setup_summary
            .as_ref()
            .map(|reference| source.summary_text(actor.connection(), reference))
            .transpose()?;
        self.start(
            scope.clone(),
            draft_ref.clone(),
            Some(request.clone()),
            permit,
            move |shared, _stop| async move {
                blocking(move || {
                    shared.prepare_manual(
                        &scope,
                        &draft_ref,
                        &prepare,
                        &request,
                        summary.as_deref(),
                    )
                })
                .await?
            },
        )
    }

    pub(crate) fn confirm(
        &self,
        confirm: ConfirmIssueSubmission,
        actor: Option<VerifiedLocal>,
        setup: Option<Arc<dyn SetupSource>>,
        permit: HostCommandPermit,
    ) -> Result<SubmissionView, WorkbenchError> {
        let actor = require_live(actor)?;
        let scope = scope(&actor, &confirm.project);
        let draft_ref = confirm.draft_ref.clone();
        let stored = self.0.load(&scope, &draft_ref)?.ok_or_else(not_found)?;
        let Some(draft) = stored.draft else {
            return self.0.stored_view(draft_ref, *stored);
        };
        let stale = || SubmissionView {
            draft_ref: draft_ref.clone(),
            state: Some(SubmissionState::Stale),
            resolution: None,
        };
        if draft.snapshot.mode != DraftMode::Confirm || confirm.expected_digest != draft.digest {
            return Ok(stale());
        }
        // A setup draft is shown only while its evidence is current, so it is
        // also confirmed only then. This precedes any claim or process.
        if Shared::setup_scoped(&draft)
            && self.0.revalidate(&draft, &actor, setup.as_ref())?.is_none()
        {
            return Ok(stale());
        }
        // A free-text draft keeps the fingerprint of the request that made it, so a later
        // quote of the reference with other content is still told apart.
        let request = match &draft.snapshot.binding {
            DraftBinding::Manual(binding) => Some(binding.request.clone()),
            _ => None,
        };
        let expected_account = confirm.expected_account;
        self.start(
            scope,
            draft_ref,
            request,
            permit,
            move |shared, stop| async move {
                shared
                    .send(draft, actor, stop, setup, expected_account)
                    .await
            },
        )
    }

    pub(crate) fn resolve(
        &self,
        resolve: ResolveIssueSubmission,
        actor: Option<VerifiedLocal>,
        permit: HostCommandPermit,
    ) -> Result<SubmissionView, WorkbenchError> {
        let actor = require_live(actor)?;
        refuse_setup_scope(&resolve.project)?;
        let reference = resolve.draft_ref;
        let scope = scope(&actor, &resolve.project);
        let request = ledger::ResolveRequest {
            operation_id: resolve.operation_id.as_str().into(),
            scope: scope.clone(),
            draft_ref: reference.as_str().into(),
            expected_attempt_id: resolve.expected_attempt_id.as_str().into(),
            decision: match resolve.decision {
                ResolutionDecision::Created { issue_url } => {
                    ledger::Decision::Created { issue_url }
                }
                ResolutionDecision::NotCreated => ledger::Decision::NotCreated,
            },
            epoch: self.0.epoch.clone(),
        };
        match self
            .0
            .db()?
            .check_issue_resolution(&request)
            .map_err(|_| unavailable())?
        {
            ledger::ResolveCheck::Eligible => {}
            ledger::ResolveCheck::Replayed => {
                return self
                    .lookup(&scope, &reference, None, None)?
                    .ok_or_else(not_found);
            }
            ledger::ResolveCheck::Rejected(reason) => return Err(resolve_rejection(reason)),
        }
        let draft_ref = reference.clone();
        let shared = self.0.clone();
        self.0
            .tasks
            .spawn_counted_tracked(
                "issue-submission-resolution",
                Some(permit),
                move |_| async move {
                    let storage = shared.storage.clone();
                    let resolved =
                        blocking(move || live(&actor).then(|| storage.resolve_issue(request)))
                            .await;
                    if matches!(resolved, Err(_) | Ok(Some(Err(_)))) {
                        tracing::warn!("Issue submission resolution could not be persisted");
                    }
                    shared.announce(draft_ref);
                    Ok(())
                },
            )
            .map_err(|_| error(ErrorCode::Busy, "Issue reporting is not accepting new work"))?;
        Ok(SubmissionView {
            draft_ref: reference,
            state: None,
            resolution: None,
        })
    }

    pub(crate) fn status(
        &self,
        get: &GetIssueSubmission,
        actor: Option<VerifiedLocal>,
        setup: Option<Arc<dyn SetupSource>>,
    ) -> Result<SubmissionView, WorkbenchError> {
        let actor = require_live(actor)?;
        let setup = setup.as_ref().map(|source| (source, &actor));
        self.lookup(&scope(&actor, &get.project), &get.draft_ref, setup, None)?
            .ok_or_else(not_found)
    }

    /// Where `gh` stands for free-text reporting, and the settings such a report follows.
    ///
    /// `gh` runs only when `check_gh` asks for it and a verified local person asked: never at
    /// start-up, never from a read that does not ask. A check runs at most once at a time, in
    /// the background, and always ends by publishing an event, whatever became of its process.
    pub(crate) fn reporting_status(
        &self,
        check_gh: bool,
        actor: Option<VerifiedLocal>,
    ) -> IssueReportingStatus {
        if actor.filter(live).is_none() {
            return IssueReportingStatus {
                reporting: None,
                gh: GhState::NotChecked,
            };
        }
        let reporting = self.0.manual_settings().ok();
        if !(self.0.gh_on_path)() {
            return IssueReportingStatus {
                reporting,
                gh: GhState::Missing,
            };
        }
        let mut cache = self.0.gh_status.lock().unwrap();
        let gh = if cache.running {
            GhState::Checking
        } else if check_gh {
            cache.running = true;
            let shared = self.0.clone();
            let spawned =
                self.0
                    .tasks
                    .spawn_counted_tracked("issue-reporting-check", None, move |stop| {
                        // Made here, not inside the future: a task that is dropped before it
                        // ever runs (a stop while it waits for admission) still ends the check.
                        let mut report = CheckReport {
                            shared: shared.clone(),
                            outcome: GhState::Unconfirmed,
                        };
                        async move {
                            let deadline = tokio::time::Instant::now() + STATUS_SAFETY_LIMIT;
                            let state =
                                gh::status(&*report.shared.runner, deadline, stop.watch()).await;
                            report.record(state);
                            Ok(())
                        }
                    });
            if spawned.is_err() {
                cache.running = false;
                cache.state = GhState::Unconfirmed;
                GhState::Unconfirmed
            } else {
                GhState::Checking
            }
        } else {
            cache.state.clone()
        };
        IssueReportingStatus { reporting, gh }
    }

    fn lookup(
        &self,
        scope: &ledger::IssueScope,
        reference: &OperationId,
        setup: Option<(&Arc<dyn SetupSource>, &VerifiedLocal)>,
        manual: Option<&str>,
    ) -> Result<Option<SubmissionView>, WorkbenchError> {
        let mut stored = self.0.load(scope, reference)?;
        // A free-text request quotes the reference together with its content. The
        // entry about to be returned is the one compared, so a reference that
        // another request already owns never yields that request's preview: not
        // when the other request registered a moment ago, and not when its
        // preview is gone (the reference was used; the person starts a new report).
        if let (Some(request), Some(found)) = (manual, &stored) {
            let same = found.draft.as_ref().is_some_and(|draft| {
                matches!(&draft.snapshot.binding, DraftBinding::Manual(binding)
                    if binding.request == request)
            });
            if !same {
                return Err(reference_used());
            }
        }
        // A setup preview is never shown from the ledger alone: its evidence
        // has to be current now, and a transient answer cannot override that.
        let mut ledger_changed = false;
        if let Some(found) = stored.as_mut() {
            let stale = match (&found.state, &found.draft) {
                (DraftState::Ready, Some(draft)) if Shared::setup_scoped(draft) => match setup {
                    Some((source, actor)) => {
                        self.0.revalidate(draft, actor, Some(source))?.is_none()
                    }
                    None => true,
                },
                _ => false,
            };
            if stale {
                found.draft = None;
                found.state = DraftState::Stale;
                ledger_changed = true;
            }
        }
        let ledger_changed = ledger_changed
            || stored
                .as_ref()
                .is_some_and(|stored| stored.state != DraftState::Ready);
        let stored = stored
            .map(|stored| self.0.stored_view(reference.clone(), *stored))
            .transpose()?;
        if ledger_changed {
            return Ok(stored);
        }
        let transient = self.0.transient.lock().unwrap();
        if let Some(view) = transient.by_ref.get(reference) {
            if view.scope != *scope {
                return Err(not_found());
            }
            if manual.is_some_and(|request| view.request.as_deref() != Some(request)) {
                return Err(reference_used());
            }
            return match &view.result {
                Some(Ok(SubmissionState::Sending)) => Ok(stored),
                // A setup preview is only what the ledger holds and the check above
                // just re-established; a transient result is not evidence.
                Some(Ok(SubmissionState::AwaitingConfirmation { .. }))
                    if scope.project == crate::setup::PROJECT =>
                {
                    Ok(stored.or(Some(SubmissionView {
                        draft_ref: reference.clone(),
                        state: None,
                        resolution: None,
                    })))
                }
                result => Ok(Some(SubmissionView {
                    draft_ref: reference.clone(),
                    state: result.clone().transpose()?,
                    resolution: None,
                })),
            };
        }
        Ok(stored)
    }

    fn start<F, Fut>(
        &self,
        scope: ledger::IssueScope,
        reference: OperationId,
        request: Option<String>,
        permit: HostCommandPermit,
        task: F,
    ) -> Result<SubmissionView, WorkbenchError>
    where
        F: FnOnce(Arc<Shared>, StopSignal) -> Fut + Send + 'static,
        Fut: Future<Output = Result<SubmissionState, WorkbenchError>> + Send + 'static,
    {
        let mut transient = self.0.transient.lock().unwrap();
        if let Some(view) = transient.by_ref.get(&reference) {
            if view.scope != scope {
                return Err(not_found());
            }
            // Registered under the lock that also admits this request, so two requests
            // for one reference cannot both be admitted with different content.
            if view.request != request {
                return Err(reference_used());
            }
            if view.result.is_none() {
                return Ok(SubmissionView {
                    draft_ref: reference,
                    state: None,
                    resolution: None,
                });
            }
        }
        transient.finished.retain(|id| *id != reference);
        transient.by_ref.insert(
            reference.clone(),
            LocalView {
                scope,
                request,
                result: None,
            },
        );
        let shared = self.0.clone();
        let draft_ref = reference.clone();
        let submitted = self.0.tasks.spawn_counted_tracked(
            "issue-submission",
            Some(permit),
            move |stop| async move {
                let result = task(shared.clone(), stop).await;
                {
                    let mut transient = shared.transient.lock().unwrap();
                    if let Some(view) = transient.by_ref.get_mut(&draft_ref) {
                        view.result = Some(result);
                    }
                    transient.finished.push_back(draft_ref.clone());
                    while transient.finished.len() > RETAIN_TRANSIENT {
                        if let Some(old) = transient.finished.pop_front() {
                            transient.by_ref.remove(&old);
                        }
                    }
                }
                shared.announce(draft_ref);
                Ok(())
            },
        );
        if submitted.is_err() {
            transient.by_ref.remove(&reference);
            return Err(error(
                ErrorCode::Busy,
                "Issue reporting is not accepting new work",
            ));
        }
        Ok(SubmissionView {
            draft_ref: reference,
            state: None,
            resolution: None,
        })
    }
}

fn not_found() -> WorkbenchError {
    error(
        ErrorCode::NotFound,
        "Issue submission or candidate not found",
    )
}

/// The reserved setup scope only holds confirmation-only setup drafts, and the report scope
/// only free-text reports. Candidate reports and resolutions have no place in either.
fn refuse_setup_scope(project: &ProjectId) -> Result<(), WorkbenchError> {
    if project.as_str() == crate::setup::PROJECT {
        return Err(error(
            ErrorCode::PermissionDenied,
            "This operation is not available for the Settings assistant",
        ));
    }
    if project.as_str() == REPORT_SCOPE_ID {
        return Err(error(
            ErrorCode::PermissionDenied,
            "This operation is not available for a report you wrote",
        ));
    }
    Ok(())
}

fn report_scope() -> ProjectId {
    ProjectId::new(REPORT_SCOPE_ID).expect("the report scope is a valid project id")
}

/// The reference is taken by a report with other content, or by one that is already over.
fn reference_used() -> WorkbenchError {
    error(
        ErrorCode::Conflict,
        "This operation ID was already used. Start a new report.",
    )
}

/// Ends a `gh` check, however it ended: the answer is recorded, the check is no longer
/// running, and the clients are told. Dropping the task (a stop) ends it as `Unconfirmed`.
struct CheckReport {
    shared: Arc<Shared>,
    outcome: GhState,
}

impl CheckReport {
    fn record(&mut self, outcome: GhState) {
        self.outcome = outcome;
    }
}

impl Drop for CheckReport {
    fn drop(&mut self) {
        {
            let mut cache = self.shared.gh_status.lock().unwrap();
            cache.running = false;
            cache.state = std::mem::replace(&mut self.outcome, GhState::Unconfirmed);
        }
        let _ = self.shared.projection.publish(UiEvent::Improvement(
            ImprovementEvent::IssueReportingChanged {},
        ));
    }
}
fn resolve_rejection(reason: ledger::ResolveRejection) -> WorkbenchError {
    match reason {
        ledger::ResolveRejection::NotFound => not_found(),
        ledger::ResolveRejection::Conflict => error(
            ErrorCode::Conflict,
            "This issue attempt can no longer be resolved with this operation",
        ),
        ledger::ResolveRejection::InvalidUrl => error(
            ErrorCode::InvalidRequest,
            "Enter a GitHub issue URL for the original destination",
        ),
    }
}

fn unavailable() -> WorkbenchError {
    error(
        ErrorCode::Internal,
        "Issue submission storage is unavailable",
    )
}
fn attention(message: &str) -> SubmissionState {
    SubmissionState::NeedsAttention {
        message: message.into(),
    }
}
fn unknown() -> SubmissionState {
    attention(
        "Check the repository’s GitHub Issues. The outcome is unknown; evorch will not resend automatically.",
    )
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, WorkbenchError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| unavailable())
}

fn digest<T: serde::Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).expect("issue submission values are serializable");
    format!("{:x}", Sha256::digest(bytes))
}

/// A saved draft, or why none was.
enum Saved {
    Done(SubmissionState),
    Draft(Box<ledger::DraftRecord>, DraftState),
}

/// What a re-check established. A setup draft carries the ledger proof to
/// present when it claims.
struct Fresh {
    setup: Option<SetupProof>,
}

impl Shared {
    fn announce(&self, draft_ref: OperationId) {
        let _ = self.projection.publish(UiEvent::Improvement(
            ImprovementEvent::IssueSubmissionChanged { draft_ref },
        ));
    }

    fn db(&self) -> Result<Database, WorkbenchError> {
        Database::open_read_only(&self.database).map_err(|_| unavailable())
    }

    /// Setup reports follow the trusted user settings alone. A collector that
    /// is off, or was off at startup, does not matter: these are explicit
    /// reports of setup problems, and `Auto` never skips the confirmation. The
    /// digest covers the configured mode, so changing it invalidates a draft.
    fn setup_settings(&self) -> Result<IssueReporting, WorkbenchError> {
        self.user_settings("setup")
    }

    /// Free-text reports follow the same trusted settings, with a digest of their own.
    fn manual_settings(&self) -> Result<IssueReporting, WorkbenchError> {
        self.user_settings("manual")
    }

    fn user_settings(&self, kind: &str) -> Result<IssueReporting, WorkbenchError> {
        let user =
            config::Config::load_issue_submission_settings(&self.config_dir).map_err(|_| {
                error(
                    ErrorCode::InvalidRequest,
                    "Read the issue submission settings in Config file before reporting",
                )
            })?;
        let mode = match user.issue_submission.mode {
            IssueSubmissionMode::Confirm => ReportingMode::Confirm,
            IssueSubmissionMode::Auto => ReportingMode::Auto,
            IssueSubmissionMode::Disabled => ReportingMode::Disabled,
        };
        let repository = format!("github.com/{}", user.issue_submission.repository.as_str());
        let settings_digest = digest(&(kind, mode, &repository));
        Ok(IssueReporting {
            mode,
            repository,
            settings_digest,
        })
    }

    fn setup_scoped(draft: &ledger::DraftRecord) -> bool {
        matches!(draft.snapshot.binding, DraftBinding::Setup(_))
            || draft.scope.project == crate::setup::PROJECT
    }

    fn reporting(&self) -> Result<IssueReporting, WorkbenchError> {
        let user =
            config::Config::load_issue_submission_settings(&self.config_dir).map_err(|_| {
                error(
                    ErrorCode::InvalidRequest,
                    "Read the issue submission settings in Config file before reporting",
                )
            })?;
        let mode = if self.collector_enabled && user.self_improvement.enabled {
            match user.issue_submission.mode {
                IssueSubmissionMode::Confirm => ReportingMode::Confirm,
                IssueSubmissionMode::Auto => ReportingMode::Auto,
                IssueSubmissionMode::Disabled => ReportingMode::Disabled,
            }
        } else {
            ReportingMode::Disabled
        };
        let repository = format!("github.com/{}", user.issue_submission.repository.as_str());
        let settings_digest = digest(&(mode, &repository));
        Ok(IssueReporting {
            mode,
            repository,
            settings_digest,
        })
    }

    fn load(
        &self,
        scope: &ledger::IssueScope,
        draft_ref: &OperationId,
    ) -> Result<Option<Box<ledger::StoredSubmission>>, WorkbenchError> {
        match self
            .db()?
            .issue_submission(scope, draft_ref.as_str(), &self.epoch)
            .map_err(|_| unavailable())?
        {
            ledger::Lookup::Found(stored) => Ok(Some(stored)),
            ledger::Lookup::Missing => Ok(None),
            ledger::Lookup::NotFound => Err(not_found()),
        }
    }

    fn prepare(
        &self,
        scope: &ledger::IssueScope,
        draft_ref: &OperationId,
        report: &ReportImprovement,
        root: &Path,
    ) -> Result<SubmissionState, WorkbenchError> {
        let Ok(settings) = self.reporting() else {
            return Ok(SubmissionState::Stale);
        };
        // `auto` never skips the confirmation: a candidate is sent only from `confirm`.
        let mode = match settings.mode {
            ReportingMode::Disabled => return Ok(SubmissionState::Disabled),
            ReportingMode::Confirm | ReportingMode::Auto => DraftMode::Confirm,
        };
        if report.expected_settings != settings.settings_digest {
            return Ok(SubmissionState::Stale);
        }
        let project = (self.slug)(root);
        let observed = self
            .db()?
            .improvement_observation(&project, report.candidate.as_str())
            .map_err(|_| unavailable())?
            .ok_or_else(not_found)?;
        let binding = ledger::CandidateBinding::from_observation(&observed);
        if binding.revision != report.expected_revision.0 || dismissed(&observed) {
            return Ok(SubmissionState::Stale);
        }
        let Some(input) = render::project(&observed, mode) else {
            return Ok(SubmissionState::Unsupported);
        };
        let repository = settings
            .repository
            .strip_prefix("github.com/")
            .expect("renderer uses explicit hostname");
        self.propose(
            scope,
            draft_ref,
            DraftBinding::Candidate(binding),
            mode,
            repository,
            input,
        )
    }

    /// Save a setup draft. It is always a confirmation draft and its result is
    /// only ever a state to show: there is no value here that could be sent.
    fn prepare_setup(
        &self,
        scope: &ledger::IssueScope,
        draft_ref: &OperationId,
        expected_settings: &str,
        grant: Option<SetupGrant>,
    ) -> Result<SubmissionState, WorkbenchError> {
        let Some(mut grant) = grant else {
            return Ok(SubmissionState::Stale);
        };
        let Ok(settings) = self.setup_settings() else {
            return Ok(SubmissionState::Stale);
        };
        if settings.mode == ReportingMode::Disabled {
            return Ok(SubmissionState::Disabled);
        }
        if expected_settings != settings.settings_digest {
            return Ok(SubmissionState::Stale);
        }
        let Some(input) = grant.input.take() else {
            return Ok(SubmissionState::Unsupported);
        };
        let binding = SetupBinding {
            epoch: self.epoch.clone(),
            summary_ref: grant.identity.summary_ref.clone(),
            fingerprint: grant.identity.fingerprint.clone(),
            settings_digest: settings.settings_digest.clone(),
            selected: grant.identity.selected,
        };
        let proof = grant.proof(&binding);
        let repository = settings
            .repository
            .strip_prefix("github.com/")
            .expect("settings use an explicit hostname");
        match self.save(
            scope,
            draft_ref,
            DraftBinding::Setup(binding),
            Some(proof),
            DraftMode::Confirm,
            repository,
            input,
        )? {
            Saved::Done(state) => Ok(state),
            Saved::Draft(draft, state) => Ok(self.wire_state(Some(&draft), state)),
        }
    }

    /// Save a report a person wrote. It is always a confirmation draft: the rendered bytes
    /// are what the person is shown and what a later `confirm` sends, nothing else.
    fn prepare_manual(
        &self,
        scope: &ledger::IssueScope,
        draft_ref: &OperationId,
        prepare: &PrepareManualIssue,
        request: &str,
        summary: Option<&str>,
    ) -> Result<SubmissionState, WorkbenchError> {
        let Ok(settings) = self.manual_settings() else {
            return Ok(SubmissionState::Stale);
        };
        if settings.mode == ReportingMode::Disabled {
            return Ok(SubmissionState::Disabled);
        }
        if prepare.expected_settings != settings.settings_digest {
            return Ok(SubmissionState::Stale);
        }
        let Some((title, body)) = render::manual(
            &render::ManualReport {
                title: &prepare.title,
                body: &prepare.body,
                include_environment: prepare.include_environment,
                summary,
            },
            &self.version,
            &self.redactor,
        ) else {
            return Ok(attention(
                "Nothing was sent: the report is too long or could not be written safely. Shorten it and review it again.",
            ));
        };
        let repository = settings
            .repository
            .strip_prefix("github.com/")
            .expect("settings use an explicit hostname");
        let snapshot = ledger::DraftSnapshot {
            binding: DraftBinding::Manual(ManualBinding {
                epoch: self.epoch.clone(),
                settings_digest: settings.settings_digest.clone(),
                request: request.into(),
            }),
            mode: DraftMode::Confirm,
            repository: repository.into(),
            title,
            body,
        };
        let draft = ledger::DraftRecord {
            draft_ref: draft_ref.as_str().into(),
            scope: scope.clone(),
            producer: MANUAL_PRODUCER.into(),
            problem_key: format!(
                "{:x}",
                Sha256::digest(format!("evorch-manual-report\0{}", draft_ref.as_str()))
            ),
            digest: digest(&snapshot),
            snapshot,
        };
        match self.persist(draft, None, Some(request))? {
            Saved::Done(state) => Ok(state),
            Saved::Draft(draft, state) => Ok(self.wire_state(Some(&draft), state)),
        }
    }

    /// Without a request (a candidate or a setup report) a candidate draft is shown only as
    /// a confirmation draft: whatever the configured mode, nothing here can be sent.
    fn propose(
        &self,
        scope: &ledger::IssueScope,
        draft_ref: &OperationId,
        binding: DraftBinding,
        mode: DraftMode,
        repo: &str,
        input: IssueDraftInput,
    ) -> Result<SubmissionState, WorkbenchError> {
        match self.save(scope, draft_ref, binding, None, mode, repo, input)? {
            Saved::Done(state) => Ok(state),
            Saved::Draft(draft, state) => Ok(self.wire_state(Some(&draft), state)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn save(
        &self,
        scope: &ledger::IssueScope,
        draft_ref: &OperationId,
        binding: DraftBinding,
        setup: Option<SetupProof>,
        mode: DraftMode,
        repo: &str,
        input: IssueDraftInput,
    ) -> Result<Saved, WorkbenchError> {
        let Some((title, body)) = render::render(&input, mode, &self.version, &self.redactor)
        else {
            return Ok(Saved::Done(attention(
                "The public report could not be safely rendered.",
            )));
        };
        let snapshot = ledger::DraftSnapshot {
            binding,
            mode,
            repository: repo.into(),
            title,
            body,
        };
        let draft = ledger::DraftRecord {
            draft_ref: draft_ref.as_str().into(),
            scope: scope.clone(),
            producer: input.topic().registration().producer.as_str().into(),
            problem_key: input.problem_key(),
            digest: digest(&snapshot),
            snapshot,
        };
        self.persist(draft, setup, None)
    }

    /// Store a rendered draft. A reference that is already stored replays what is stored;
    /// for a free-text request (`request`) that is only the same request's own draft, and
    /// any other is a conflict, so a draft is never handed to a request it does not belong to.
    fn persist(
        &self,
        draft: ledger::DraftRecord,
        setup: Option<SetupProof>,
        request: Option<&str>,
    ) -> Result<Saved, WorkbenchError> {
        let reference = OperationId::new(draft.draft_ref.clone()).map_err(|_| unavailable())?;
        let scope = draft.scope.clone();
        let saved = match setup {
            Some(proof) => {
                self.storage
                    .save_setup_issue_draft(draft.clone(), self.epoch.clone(), proof)
            }
            None => self
                .storage
                .save_issue_draft(draft.clone(), self.epoch.clone()),
        }
        .map_err(|_| unavailable())?;
        let state = match saved {
            ledger::SaveDraft::Saved(state) => state,
            ledger::SaveDraft::Replay => {
                let stored = self.load(&scope, &reference)?.ok_or_else(not_found)?;
                if let Some(request) = request {
                    let own = stored.draft.as_ref().is_some_and(|stored| {
                        matches!(&stored.snapshot.binding, DraftBinding::Manual(binding)
                            if binding.request == request)
                    });
                    if !own {
                        return Err(reference_used());
                    }
                }
                return Ok(Saved::Done(
                    self.wire_state(stored.draft.as_ref(), stored.state),
                ));
            }
            ledger::SaveDraft::NotFound => return Err(not_found()),
            ledger::SaveDraft::Stale => return Ok(Saved::Done(SubmissionState::Stale)),
        };
        Ok(Saved::Draft(Box::new(draft), state))
    }

    fn stored_view(
        &self,
        draft_ref: OperationId,
        stored: ledger::StoredSubmission,
    ) -> Result<SubmissionView, WorkbenchError> {
        let resolution = stored
            .resolution
            .map(|target| {
                Ok::<_, WorkbenchError>(ResolutionTarget {
                    attempt_id: OperationId::new(target.attempt_id).map_err(|_| unavailable())?,
                    repository: format!("github.com/{}", target.repository),
                })
            })
            .transpose()?;
        Ok(SubmissionView {
            draft_ref,
            state: Some(self.wire_state(stored.draft.as_ref(), stored.state)),
            resolution,
        })
    }

    fn wire_state(
        &self,
        draft: Option<&ledger::DraftRecord>,
        state: DraftState,
    ) -> SubmissionState {
        match state {
            DraftState::Ready => {
                let Some(draft) = draft.filter(|draft| draft.snapshot.mode == DraftMode::Confirm)
                else {
                    return SubmissionState::Stale;
                };
                SubmissionState::AwaitingConfirmation {
                    preview: IssuePreview {
                        repository: format!("github.com/{}", draft.snapshot.repository),
                        title: draft.snapshot.title.clone(),
                        body: draft.snapshot.body.clone(),
                        digest: draft.digest.clone(),
                    },
                }
            }
            DraftState::Sending { attempt_id }
                if self.active.lock().unwrap().contains(&attempt_id) =>
            {
                SubmissionState::Sending
            }
            DraftState::Sending { .. } | DraftState::Unknown => unknown(),
            DraftState::Stale | DraftState::NotSent(NotSentReason::Stale) => SubmissionState::Stale,
            DraftState::Sent(receipt) => SubmissionState::Sent {
                issue_url: receipt.issue_url,
                issue_number: receipt.issue_number,
            },
            DraftState::AlreadySent(_) => SubmissionState::AlreadySent,
            DraftState::NotSent(NotSentReason::MissingGh) => attention(
                "Install GitHub CLI (gh), then manually report again. No issue was created.",
            ),
            DraftState::NotSent(NotSentReason::AuthFailed) => attention(
                "No issue was created: gh is not signed in as the account shown on the confirmation screen (the account changed or signed out), or gh could not confirm it. Review the report again.",
            ),
            DraftState::NotSent(NotSentReason::CreateNotStarted) => attention(
                "Issue creation did not start. Check GitHub access, then manually report again.",
            ),
        }
    }

    /// Whether `draft` may still be shown or sent, and the proof a setup draft
    /// needs to claim. Each binding is re-established from its own evidence.
    fn revalidate(
        &self,
        draft: &ledger::DraftRecord,
        actor: &VerifiedLocal,
        setup: Option<&Arc<dyn SetupSource>>,
    ) -> Result<Option<Fresh>, WorkbenchError> {
        match &draft.snapshot.binding {
            DraftBinding::Candidate(binding) => Ok((draft.scope.project != crate::setup::PROJECT
                && draft.scope.project != REPORT_SCOPE_ID
                && self.revalidate_candidate(draft, binding)?)
            .then_some(Fresh { setup: None })),
            DraftBinding::Manual(binding) => Ok(self
                .current_manual(draft, binding)
                .then_some(Fresh { setup: None })),
            DraftBinding::Setup(binding) => Ok(setup
                .and_then(|source| self.current_setup(draft, binding, source, actor))
                .map(|grant| Fresh {
                    setup: Some(grant.proof(binding)),
                })),
        }
    }

    /// The setup draft's settings, evidence and public bytes are as they were
    /// when the user was shown it.
    fn current_setup(
        &self,
        draft: &ledger::DraftRecord,
        binding: &SetupBinding,
        source: &Arc<dyn SetupSource>,
        actor: &VerifiedLocal,
    ) -> Option<SetupGrant> {
        if draft.snapshot.mode != DraftMode::Confirm
            || draft.producer != SETUP_PRODUCER
            || draft.scope.project != crate::setup::PROJECT
            || binding.epoch != self.epoch
        {
            return None;
        }
        let settings = self.setup_settings().ok()?;
        if settings.mode == ReportingMode::Disabled
            || settings.settings_digest != binding.settings_digest
            || settings.repository.strip_prefix("github.com/") != Some(&draft.snapshot.repository)
        {
            return None;
        }
        let mut grant = source.verify(actor.connection(), binding)?;
        let input = grant.input.take()?;
        let (title, body) =
            render::render(&input, DraftMode::Confirm, &self.version, &self.redactor)?;
        (input.topic().registration().producer.as_str() == draft.producer
            && input.problem_key() == draft.problem_key
            && title == draft.snapshot.title
            && body == draft.snapshot.body
            && digest(&draft.snapshot) == draft.digest)
            .then_some(grant)
    }

    /// The free-text draft was prepared by this core run under the settings in force now, and
    /// its stored bytes are the ones whose digest the person confirmed.
    fn current_manual(&self, draft: &ledger::DraftRecord, binding: &ManualBinding) -> bool {
        if draft.snapshot.mode != DraftMode::Confirm
            || draft.producer != MANUAL_PRODUCER
            || draft.scope.project != REPORT_SCOPE_ID
            || binding.epoch != self.epoch
        {
            return false;
        }
        let Ok(settings) = self.manual_settings() else {
            return false;
        };
        settings.mode != ReportingMode::Disabled
            && settings.settings_digest == binding.settings_digest
            && settings.repository.strip_prefix("github.com/") == Some(&draft.snapshot.repository)
            && digest(&draft.snapshot) == draft.digest
    }

    fn revalidate_candidate(
        &self,
        draft: &ledger::DraftRecord,
        binding: &ledger::CandidateBinding,
    ) -> Result<bool, WorkbenchError> {
        let Ok(settings) = self.reporting() else {
            return Ok(false);
        };
        let mode = match settings.mode {
            ReportingMode::Confirm | ReportingMode::Auto => DraftMode::Confirm,
            ReportingMode::Disabled => return Ok(false),
        };
        if mode != draft.snapshot.mode
            || settings.repository.strip_prefix("github.com/") != Some(&draft.snapshot.repository)
        {
            return Ok(false);
        }
        let Some(observed) = self
            .db()?
            .improvement_observation(&binding.storage_project, &binding.candidate)
            .map_err(|_| unavailable())?
        else {
            return Ok(false);
        };
        if dismissed(&observed) || ledger::CandidateBinding::from_observation(&observed) != *binding
        {
            return Ok(false);
        }
        let Some(input) = render::project(&observed, mode) else {
            return Ok(false);
        };
        let Some((title, body)) = render::render(&input, mode, &self.version, &self.redactor)
        else {
            return Ok(false);
        };
        Ok(
            input.topic().registration().producer.as_str() == draft.producer
                && input.problem_key() == draft.problem_key
                && title == draft.snapshot.title
                && body == draft.snapshot.body
                && digest(&draft.snapshot) == draft.digest,
        )
    }

    async fn send(
        self: &Arc<Self>,
        draft: ledger::DraftRecord,
        actor: VerifiedLocal,
        stop: StopSignal,
        setup: Option<Arc<dyn SetupSource>>,
        expected_account: Option<String>,
    ) -> Result<SubmissionState, WorkbenchError> {
        let Some(fresh) = self.check(&draft, &actor, &setup).await? else {
            return Ok(SubmissionState::Stale);
        };
        if !live(&actor) || stop.is_stopped() {
            return Ok(SubmissionState::Stale);
        }
        let attempt = ledger::Attempt {
            id: uuid::Uuid::new_v4().to_string(),
            epoch: self.epoch.clone(),
        };
        let _active = Active::new(self, attempt.id.clone());
        let claim = ledger::ClaimRequest {
            scope: draft.scope.clone(),
            draft_ref: draft.draft_ref.clone(),
            digest: draft.digest.clone(),
            attempt: attempt.clone(),
            setup: fresh.setup,
        };
        let storage = self.storage.clone();
        match blocking(move || storage.claim_issue(claim))
            .await?
            .map_err(|_| unavailable())?
        {
            ledger::Claim::NotFound => return Err(not_found()),
            ledger::Claim::Refused(state) => return Ok(self.wire_state(Some(&draft), state)),
            ledger::Claim::Acquired => {}
        }
        let deadline = tokio::time::Instant::now() + gh::SEND_SAFETY_LIMIT;
        let reference = OperationId::new(draft.draft_ref.clone()).map_err(|_| unavailable())?;
        self.announce(reference.clone());
        let setup_stale = if setup.is_some() {
            !matches!(self.check(&draft, &actor, &setup).await, Ok(Some(_)))
        } else {
            false
        };
        let result = if !live(&actor) || stop.is_stopped() || setup_stale {
            Finish::NotSent(NotSentReason::Stale)
        } else if let Err(reason) = may_send(
            &gh::status(&*self.runner, deadline, stop.watch()).await,
            expected_account.as_deref(),
        ) {
            Finish::NotSent(reason)
        } else if !matches!(self.check(&draft, &actor, &setup).await, Ok(Some(_)))
            || !live(&actor)
            || stop.is_stopped()
        {
            Finish::NotSent(NotSentReason::Stale)
        } else {
            gh::create(
                &*self.runner,
                &draft.snapshot.repository,
                &draft.snapshot.title,
                draft.snapshot.body.clone(),
                deadline,
                stop.watch(),
            )
            .await
        };
        let finish = ledger::FinishRequest {
            producer: draft.producer.clone(),
            problem_key: draft.problem_key.clone(),
            attempt: attempt.clone(),
            result,
        };
        let storage = self.storage.clone();
        if !matches!(
            blocking(move || storage.finish_issue(finish)).await,
            Ok(Ok(true))
        ) {
            let storage = self.storage.clone();
            let fallback = ledger::FinishRequest {
                producer: draft.producer.clone(),
                problem_key: draft.problem_key.clone(),
                attempt,
                result: Finish::Unknown,
            };
            let _ = blocking(move || storage.finish_issue(fallback)).await;
        }
        Ok(self
            .load(&draft.scope, &reference)?
            .map_or_else(unknown, |stored| {
                self.wire_state(stored.draft.as_ref(), stored.state)
            }))
    }

    async fn check(
        self: &Arc<Self>,
        draft: &ledger::DraftRecord,
        actor: &VerifiedLocal,
        setup: &Option<Arc<dyn SetupSource>>,
    ) -> Result<Option<Fresh>, WorkbenchError> {
        let (shared, draft) = (self.clone(), draft.clone());
        let (actor, setup) = (actor.clone(), setup.clone());
        blocking(move || shared.revalidate(&draft, &actor, setup.as_ref())).await?
    }
}

/// Whether `gh`, asked just before the issue is created, is signed in as the account the
/// confirmation screen showed. A name that was shown is never sent under another name, and
/// never when `gh` cannot say who it is; without a shown name any signed-in `gh` may send.
fn may_send(state: &GhState, expected: Option<&str>) -> Result<(), NotSentReason> {
    match (state, expected) {
        (GhState::SignedIn { account }, Some(expected)) => account
            .as_deref()
            .is_some_and(|account| account.eq_ignore_ascii_case(expected))
            .then_some(())
            .ok_or(NotSentReason::AuthFailed),
        (GhState::SignedIn { .. }, None) => Ok(()),
        (GhState::Missing, _) => Err(NotSentReason::MissingGh),
        _ => Err(NotSentReason::AuthFailed),
    }
}

fn dismissed(observed: &ImprovementObservation) -> bool {
    observed.selected.status == ImprovementStatus::Dismissed
        || observed.latest_status == ImprovementStatus::Dismissed
}

struct Active<'a> {
    shared: &'a Shared,
    id: String,
}
impl<'a> Active<'a> {
    fn new(shared: &'a Shared, id: String) -> Self {
        shared.active.lock().unwrap().insert(id.clone());
        Self { shared, id }
    }
}
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.shared.active.lock().unwrap().remove(&self.id);
    }
}

#[cfg(test)]
mod tests;
