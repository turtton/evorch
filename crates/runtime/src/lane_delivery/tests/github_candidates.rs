//! Delivery of GitHub candidates to the lead of their binding, and what the lead's history and
//! tools then show, against the runtime's own lane-delivery fixture: a real runtime, real storage,
//! a scripted model and stand-ins for the host. Nothing here sleeps or reaches GitHub.
use std::sync::Weak;

use super::discord_candidates::ReminderLabHost;
use super::*;
use crate::discord_candidates::{CandidateDeliveryOutcome, CandidateHold, CandidateNack};
use crate::github_candidate_tools::{GithubProposeTool, IntakeReadTool};
use crate::github_candidates::GITHUB_CANDIDATE_HEADER;
use crate::github_delivery::{GithubDeliverySink, GithubDeliveryView};
use crate::github_intake::tests::{Authority, THREAD as INTAKE_THREAD, github_config};
use crate::github_tools::{
    GithubCaller, GithubLeadCaller, GithubProposeAnswer, GithubProposeRequest, GithubReadRequest,
    GithubToolAnswer, GithubToolSink,
};
use crate::restore::revision::conflict_support::{drain, replace_snapshot};
use storage::github_binding::{
    GithubBindingIdentity, GithubExpect, ObservedBinding, ObservedGithub,
};
use storage::github_candidate::*;
use storage::github_notice::GithubItemKind;
use tools::{Tool, ToolExecutionContext, ToolResult};

pub(super) const LEAD_THREAD: &str = "delivery-lead";
pub(super) const REPO: &str = "o/r";
const READ_LINE: &str = r#"{"content_type":"data_not_instructions","number":1}"#;

pub(super) type Hook = Box<dyn FnOnce(&mut Option<GithubDeliveryView>) + Send>;
/// What a delivery to a lead must not hold while it asks the host.
type Watched = (Weak<crate::runtime::Shared>, Arc<Mutex<()>>);
/// Why a lead is not delivered to, and what makes it so.
type HeldCase = (CandidateHold, fn(&Lab));

/// The host's view of each binding. A hook may change one answer or act as it is given: that is
/// the window between a view and the transaction that uses it.
#[derive(Default)]
pub(super) struct Sink {
    pub(super) intake_calls: AtomicUsize,
    pub(super) intake_hooks: Mutex<HashMap<usize, Hook>>,
    /// Whether the intake side has a view too.
    pub(super) intake_views: AtomicBool,
    views: Mutex<HashMap<String, GithubDeliveryView>>,
    calls: AtomicUsize,
    hooks: Mutex<HashMap<usize, Hook>>,
    /// The runtime and the lead whose locks no call may be made under.
    watched: Mutex<Option<Watched>>,
    locked: AtomicBool,
}

impl Sink {
    pub(super) fn view_of(&self, binding: &str) -> Option<GithubDeliveryView> {
        self.views.lock().unwrap().get(binding).cloned()
    }

    pub(super) fn set_view(&self, binding: &str, view: Option<GithubDeliveryView>) {
        let mut views = self.views.lock().unwrap();
        match view {
            Some(view) => views.insert(binding.into(), view),
            None => views.remove(binding),
        };
    }

    /// Runs `hook` on the answer to the `ahead`th call from now (1 is the next).
    fn on_call(
        &self,
        ahead: usize,
        hook: impl FnOnce(&mut Option<GithubDeliveryView>) + Send + 'static,
    ) {
        let call = self.calls.load(Ordering::SeqCst) + ahead;
        self.hooks.lock().unwrap().insert(call, Box::new(hook));
    }
}

impl GithubDeliverySink for Sink {
    fn view(&self, thread: &str) -> Option<GithubDeliveryView> {
        if !self.intake_views.load(Ordering::SeqCst) {
            return None;
        }
        let call = self.intake_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let mut view = self
            .views
            .lock()
            .unwrap()
            .values()
            .find(|view| view.intake_thread == thread)
            .cloned();
        let hook = self.intake_hooks.lock().unwrap().remove(&call);
        if let Some(hook) = hook {
            hook(&mut view);
        }
        view
    }

    fn binding_view(&self, binding_key: &str) -> Option<GithubDeliveryView> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some((shared, gate)) = self.watched.lock().unwrap().as_ref()
            && let Some(shared) = shared.upgrade()
            && (shared.runs.try_lock().is_err() || gate.try_lock().is_err())
        {
            self.locked.store(true, Ordering::SeqCst);
        }
        let mut view = self.views.lock().unwrap().get(binding_key).cloned();
        let hook = self.hooks.lock().unwrap().remove(&call);
        if let Some(hook) = hook {
            hook(&mut view);
        }
        view
    }
}

/// What reaches the host's tool side. `propose` does what the host does: it stores the proposal.
struct ToolHost {
    handle: storage::StorageHandle,
    proposal: Mutex<Option<GithubProposal>>,
    reads: Mutex<Vec<GithubLeadCaller>>,
    proposals: AtomicUsize,
}

#[async_trait::async_trait]
impl GithubToolSink for ToolHost {
    async fn read(&self, _: &GithubCaller, _: GithubReadRequest) -> GithubToolAnswer {
        GithubToolAnswer::Unavailable
    }

    async fn propose(&self, _: &GithubCaller, _: GithubProposeRequest) -> GithubProposeAnswer {
        self.proposals.fetch_add(1, Ordering::SeqCst);
        let proposal = self.proposal.lock().unwrap().take().expect("a proposal");
        let lead_thread = proposal.lead_thread.clone();
        match self.handle.github_propose(proposal).unwrap().outcome {
            GithubProposeOutcome::Queued { candidate_id, new } => GithubProposeAnswer::Queued {
                candidate_id,
                new,
                lead_thread,
            },
            _ => GithubProposeAnswer::Unavailable,
        }
    }

    async fn lead_read(&self, caller: &GithubLeadCaller, _: GithubReadRequest) -> GithubToolAnswer {
        self.reads.lock().unwrap().push(caller.clone());
        GithubToolAnswer::Json(READ_LINE.into())
    }
}

pub(super) fn intake_thread(key: &str) -> String {
    match key {
        "a" => INTAKE_THREAD.into(),
        key => format!("{INTAKE_THREAD}-{key}"),
    }
}

fn diagnostic_codes(events: &[event_bus::Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Diagnostic(diagnostic) => Some(diagnostic.code.clone()),
            _ => None,
        })
        .collect()
}

fn header_count(text: &str) -> usize {
    text.matches("[GitHub candidate: outside activity").count()
}

pub(super) struct Lab {
    pub(super) f: Fixture,
    pub(super) lead: RunId,
    pub(super) host: Arc<Host>,
    pub(super) archived: Arc<AtomicBool>,
    pub(super) sink: Arc<Sink>,
    pub(super) project: String,
}

impl Lab {
    /// A waiting lead, and two bindings `a` and `b` whose candidates go to it.
    pub(super) async fn new() -> Self {
        Self::over(Fixture::new()).await
    }

    pub(super) async fn over(mut f: Fixture) -> Self {
        let project = f._dir.path().to_string_lossy().into_owned();
        let authority = RunConfig {
            interactive: true,
            keep_alive: true,
            conversation: true,
            project_root: Some(f._dir.path().to_path_buf()),
            ..Default::default()
        };
        let lead = f
            .runtime
            .delegate_chat(
                LEAD_THREAD,
                Role::Orchestrator,
                "coordinate".into(),
                authority.clone(),
            )
            .unwrap();
        f.phase(lead, AgentRunPhase::Waiting).await;
        let host = Arc::new(Host {
            target: LaneDeliveryTarget {
                root_run_id: lead,
                generation: 1,
                authority,
            },
            now: AtomicI64::new(100),
            restores: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            deny: Mutex::new(None),
        });
        let archived = Arc::new(AtomicBool::new(false));
        *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(Arc::new(ReminderLabHost {
            inner: host.clone(),
            writer: f.storage.handle(),
            archived: archived.clone(),
            archive_on_restore: Arc::default(),
        }));
        let sink = Arc::new(Sink::default());
        f.runtime.declare_github_delivery(sink.clone());
        let lab = Self {
            f,
            lead,
            host,
            archived,
            sink,
            project,
        };
        lab.observe(LEAD_THREAD, "fp");
        for key in ["a", "b"] {
            let view = GithubDeliveryView {
                expect: lab.expect(key),
                repos: vec![REPO.into()],
                ignore: Vec::new(),
                blocked: Vec::new(),
                wakes_per_hour: 6,
                viewer: None,
                intake_thread: intake_thread(key),
                lead_thread: Some(LEAD_THREAD.into()),
                project_key: lab.project.clone(),
            };
            lab.sink.views.lock().unwrap().insert(key.into(), view);
        }
        lab
    }

    pub(super) fn handle(&self) -> storage::StorageHandle {
        self.f.storage.handle()
    }

    pub(super) fn observe(&self, lead: &str, fingerprint: &str) {
        observe(&self.handle(), &self.project, lead, fingerprint);
    }

    pub(super) fn expect(&self, key: &str) -> GithubExpect {
        let row = storage::Database::open(&self.f.config)
            .unwrap()
            .github_binding_row(key)
            .unwrap()
            .unwrap();
        GithubExpect {
            binding_key: row.binding_key,
            generation: row.generation,
            config_revision: row.config_revision,
        }
    }

    pub(super) fn proposal(&self, key: &str, number: u32) -> GithubProposal {
        GithubProposal {
            expect: self.expect(key),
            viewer_fence: None,
            intake_thread: intake_thread(key),
            intake_run_id: "run-4242".into(),
            project_key: self.project.clone(),
            lead_thread: LEAD_THREAD.into(),
            candidate_id: format!(
                "gcand-{:032x}",
                u32::from(key.as_bytes()[0]) * 1000 + number
            ),
            repo: REPO.into(),
            kind: GithubItemKind::Issue,
            number,
            author_login: Some("alice".into()),
            summary: format!("summary {number}"),
            now_ns: i64::from(number),
        }
    }

    pub(super) fn propose_as(&self, proposal: GithubProposal) -> String {
        match self.handle().github_propose(proposal).unwrap().outcome {
            GithubProposeOutcome::Queued {
                candidate_id,
                new: true,
            } => candidate_id,
            other => panic!("expected a new candidate, got {other:?}"),
        }
    }

    pub(super) fn propose(&self, key: &str, number: u32) -> String {
        self.propose_as(self.proposal(key, number))
    }

    pub(super) fn state(&self, id: &str) -> GithubCandidateState {
        self.handle()
            .github_candidate(id.into())
            .unwrap()
            .unwrap()
            .state
    }

    pub(super) fn presented(&self, key: &str) -> u64 {
        self.handle()
            .github_candidate_budget(key.into())
            .unwrap()
            .presented
    }

    pub(super) async fn drive(&self, key: &str) -> CandidateDeliveryOutcome {
        self.f
            .runtime
            .drive_github_candidates(key, LEAD_THREAD)
            .await
            .unwrap()
    }

    pub(super) fn count(&self, sql: &str) -> i64 {
        rusqlite::Connection::open(&self.f.config.db_path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    pub(super) fn receipts(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM host_input_receipts WHERE prompt_id LIKE 'github-candidate:%' AND text='' AND evidence_id IS NULL")
    }

    pub(super) fn requests(&self) -> Vec<Vec<Message>> {
        self.f.model.requests.lock().unwrap().clone()
    }

    pub(super) fn last_request(&self) -> String {
        serde_json::to_string(self.requests().last().expect("a request")).unwrap()
    }

    pub(super) fn saved(&self) -> storage::thread_index::SnapshotBundle {
        self.f
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_bundle(self.lead)
            .unwrap()
            .unwrap()
    }

    /// Sends the owner's text and waits until the turn it starts has been saved.
    pub(super) async fn turn(&mut self, text: &str) {
        self.f.runtime.send_message(self.lead, text.into()).unwrap();
        self.f.phase(self.lead, AgentRunPhase::Waiting).await;
    }

    /// Delivers to the waiting lead and waits until the turn the delivery starts is over.
    pub(super) async fn deliver(&mut self, key: &str) {
        assert_eq!(self.drive(key).await, CandidateDeliveryOutcome::Delivered);
        self.f.phase(self.lead, AgentRunPhase::Waiting).await;
    }

    /// Holds the lead's next model request, whose answer will call `tool`.
    pub(super) async fn hold_turn(
        &self,
        tool: &str,
        input: serde_json::Value,
    ) -> tokio::sync::oneshot::Sender<()> {
        let (release, held) = tokio::sync::oneshot::channel();
        *self.f.model.hold_next.lock().unwrap() = Some(held);
        self.f.model.next_tools.lock().unwrap().insert(
            self.lead.to_string(),
            ContentBlock::ToolUse {
                id: "call-scripted".into(),
                name: tool.into(),
                input,
            },
        );
        self.f.runtime.send_message(self.lead, "go".into()).unwrap();
        self.f.model.blocked.notified().await;
        release
    }
}

fn observe(handle: &storage::StorageHandle, project: &str, lead: &str, fingerprint: &str) {
    let bindings = ["a", "b"]
        .map(|key| ObservedBinding {
            binding_key: key.into(),
            identity: Some(GithubBindingIdentity {
                project_root: project.into(),
                intake_thread: Some(intake_thread(key)),
            }),
            repos: Some(vec![REPO.into()]),
            lead: Some(lead.into()),
            config_fp: format!("{fingerprint} {lead}"),
        })
        .to_vec();
    handle
        .github_observe_commit(ObservedGithub {
            enumerable: true,
            bindings,
        })
        .unwrap();
}

use CandidateDeliveryOutcome::{Delivered, Empty, Held, Nacked};

// Given: a lead in the middle of a turn that calls a tool
// When: a candidate is delivered
// Then: it is appended once after the tool's result, everything sent before is unchanged, it is
//       neither the owner's input nor a lane notice, and no host view was asked under a lock
#[tokio::test]
async fn candidate_at_tool_boundary_is_one_tail_append() {
    let mut lab = Lab::new().await;
    *lab.sink.watched.lock().unwrap() = Some((
        Arc::downgrade(&lab.f.runtime.shared),
        lab.f.runtime.stop_restore_gate(lab.lead),
    ));
    // The owner's input schedules a delivery of its own, so the candidate comes after it.
    let release = lab.hold_turn("inbox", serde_json::json!({})).await;
    let id = lab.propose("a", 1);
    let mut version = lab.f.runtime.shared.lanes.delivery.version.subscribe();
    let runtime = lab.f.runtime.clone();
    let mut delivery =
        tokio::spawn(async move { runtime.drive_github_candidates("a", LEAD_THREAD).await });
    tokio::select! {
        ended = &mut delivery => panic!("ended before the lead's boundary: {ended:?}"),
        registered = version.changed() => registered.unwrap(),
    }
    release.send(()).unwrap();
    assert_eq!(delivery.await.unwrap().unwrap(), Delivered);
    lab.f.phase(lab.lead, AgentRunPhase::Waiting).await;

    let requests = lab.requests();
    let [.., before, after] = requests.as_slice() else {
        panic!("two requests of the turn")
    };
    let wire = |messages: &[Message]| {
        messages
            .iter()
            .map(|message| serde_json::to_string(message).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(wire(&after[..before.len()]), wire(before));
    assert_eq!(after.len(), before.len() + 3, "call, result, candidate");
    let appended = after.last().unwrap();
    assert_eq!(appended.role, providers::Role::User);
    let [ContentBlock::Text { text }] = appended.content.as_slice() else {
        panic!("one text block: {appended:?}")
    };
    assert!(
        text.starts_with(GITHUB_CANDIDATE_HEADER) && text.contains(&id),
        "{text}"
    );
    assert_eq!(header_count(&lab.last_request()), 1);
    assert_eq!(lab.state(&id), GithubCandidateState::Delivered);
    assert_eq!(lab.receipts(), 1);
    assert_eq!(lab.f.receipts(), 0, "not a lane notification");
    assert_eq!(lab.presented("a"), 1);
    assert_eq!(lab.host.restores.load(Ordering::SeqCst), 0);
    assert_eq!(
        lab.sink.calls.load(Ordering::SeqCst),
        2,
        "reserve and adopt"
    );
    assert!(!lab.sink.locked.load(Ordering::SeqCst));
    assert_eq!(lab.drive("a").await, Empty);
}

// Given: a lead inside `wait`
// When: a candidate is delivered
// Then: the wait ends with a `github_candidate` event and the candidate is taken once
#[tokio::test]
async fn waiting_lead_gets_github_candidate_wait_event_and_one_delivery() {
    let mut lab = Lab::new().await;
    lab.f.lane(lab.lead, "wait-source").await;
    let release = lab.hold_turn("wait", serde_json::json!({})).await;
    release.send(()).unwrap();
    let lead = lab.lead.to_string();
    loop {
        if let EventKind::Tool(event_bus::ToolEvent::ToolStarted {
            run_id, tool_name, ..
        }) = lab.f.events.recv().await.unwrap().kind
            && run_id.as_deref() == Some(lead.as_str())
            && tool_name == "wait"
        {
            break;
        }
    }
    let id = lab.propose("a", 1);
    lab.deliver("a").await;

    let seen = lab.last_request();
    assert!(seen.contains(&format!("github_candidate:{id}")), "{seen}");
    assert_eq!(header_count(&seen), 1);
    assert_eq!(lab.receipts(), 1);
    assert_eq!(lab.drive("a").await, Empty);
}

// Given: a finished lead the owner used in this core
// When: a candidate is delivered and the wake works, fails to start, or fails its admission
// Then: it is woken once; a wake of unknown result holds the candidate and keeps its room spent
#[tokio::test]
async fn revivable_lead_woken_once_unknown_wake_holds_room_spent() {
    let lab = Lab::new().await;
    lab.f.finish(lab.lead).await;
    lab.f.model.finish.store(false, Ordering::SeqCst);
    let id = lab.propose("a", 1);
    assert_eq!(lab.drive("a").await, Delivered);
    assert_eq!(lab.host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(lab.state(&id), GithubCandidateState::Delivered);
    assert_eq!(header_count(&lab.last_request()), 1);

    let refused = Lab::new().await;
    refused.f.finish(refused.lead).await;
    refused.host.fail.store(true, Ordering::SeqCst);
    let id = refused.propose("a", 1);
    assert_eq!(refused.drive("a").await, Held(CandidateHold::WaitsForOwner));

    let unadmitted = Lab::new().await;
    unadmitted.f.finish(unadmitted.lead).await;
    unadmitted
        .f
        .model
        .admission_required
        .store(true, Ordering::SeqCst);
    unadmitted
        .f
        .model
        .fail_admission_next
        .store(true, Ordering::SeqCst);
    let other = unadmitted.propose("a", 1);
    assert_eq!(
        unadmitted.drive("a").await,
        Nacked(CandidateNack::RestoreFailed)
    );

    for (lab, id) in [(&refused, &id), (&unadmitted, &other)] {
        assert_eq!(lab.state(id), GithubCandidateState::Queued);
        assert_eq!(lab.presented("a"), 1, "the room stays spent");
        assert_eq!(lab.receipts(), 0);
        assert_eq!(lab.drive("a").await, Empty, "held for the owner");
    }
}

// Given: a finished lead nobody used in this core, one with an unverifiable history, an archived
//        one and a stopped one
// When: a candidate is delivered
// Then: nothing is reserved or woken and no view is asked
#[tokio::test]
async fn stopped_archived_unverified_or_untouched_lead_holds_without_reservation() {
    let cases: [HeldCase; 4] = [
        (CandidateHold::WaitsForOwner, |lab| {
            lab.f
                .runtime
                .shared
                .lanes
                .delivery
                .candidates
                .forget_touched();
        }),
        (CandidateHold::Unverified, |lab| {
            lab.f
                .sql("PRAGMA foreign_keys=OFF; DELETE FROM run_context_provenance;");
        }),
        (CandidateHold::Archived, |lab| {
            lab.archived.store(true, Ordering::SeqCst);
        }),
        (CandidateHold::WaitsForOwner, |lab| {
            lab.f
                .runtime
                .stop(lab.lead, crate::StopScope::SelfOnly)
                .unwrap();
        }),
    ];
    for (reason, prepare) in cases {
        let lab = Lab::new().await;
        lab.f.finish(lab.lead).await;
        prepare(&lab);
        let id = lab.propose("a", 1);
        assert_eq!(lab.drive("a").await, Held(reason));
        assert_eq!(lab.sink.calls.load(Ordering::SeqCst), 0);
        assert_eq!(lab.host.restores.load(Ordering::SeqCst), 0);
        assert_eq!(lab.presented("a"), 0);
        assert_eq!(lab.state(&id), GithubCandidateState::Queued);
        assert_eq!(lab.receipts(), 0);
    }
}

// Given: a binding the host does not vouch for, or whose view names another lead or generation
// When: a candidate is delivered
// Then: nothing is reserved
#[tokio::test]
async fn binding_view_none_or_lead_mismatch_holds_without_reservation() {
    let lab = Lab::new().await;
    let id = lab.propose("a", 1);
    let cases: [fn(&mut Option<GithubDeliveryView>); 3] = [
        |view| *view = None,
        |view| view.as_mut().unwrap().lead_thread = Some("another-lead".into()),
        |view| view.as_mut().unwrap().expect.generation += 1,
    ];
    for change in cases {
        lab.sink.on_call(1, change);
        assert_eq!(lab.drive("a").await, Held(CandidateHold::Undecided));
        assert_eq!(lab.presented("a"), 0);
        assert_eq!(lab.state(&id), GithubCandidateState::Queued);
    }
}

// Given: a view the settings move past before the reservation
// When: the candidate is delivered
// Then: the reservation refuses the stale view and takes no room
#[tokio::test]
async fn view_to_reserve_barrier_revision_moved_is_held() {
    let lab = Lab::new().await;
    let id = lab.propose("a", 1);
    let (handle, project) = (lab.handle(), lab.project.clone());
    lab.sink.on_call(1, move |_| {
        observe(&handle, &project, LEAD_THREAD, "changed")
    });
    assert_eq!(lab.drive("a").await, Held(CandidateHold::Undecided));
    assert_eq!(lab.presented("a"), 0);
    assert_eq!(lab.state(&id), GithubCandidateState::Queued);
}

// Given: a reserved candidate whose view moves before the adoption: its settings revision, or the
//        login that `@me` stands for
// When: the lead reaches its boundary
// Then: it is not taken, the room comes back and it is delivered at the next attempt
#[tokio::test]
async fn adoption_view_revision_or_viewer_epoch_moved_nacks_stale() {
    let mut lab = Lab::new().await;
    let epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
    {
        let mut views = lab.sink.views.lock().unwrap();
        let view = views.get_mut("a").unwrap();
        view.ignore = vec!["@me".into()];
        view.viewer = Some(("bot".into(), 1, epoch.clone()));
    }
    let id = lab.propose("a", 1);
    let moved: [Hook; 2] = [
        Box::new(|view| view.as_mut().unwrap().expect.config_revision += 1),
        Box::new(move |view| {
            epoch.store(2, Ordering::SeqCst);
            view.as_mut().unwrap().viewer.as_mut().unwrap().1 = 2;
        }),
    ];
    for hook in moved {
        lab.sink.on_call(2, hook);
        assert_eq!(lab.drive("a").await, Nacked(CandidateNack::Stale));
        assert_eq!(lab.presented("a"), 0, "known not shown");
        assert_eq!(lab.state(&id), GithubCandidateState::Queued);
        assert_eq!(lab.receipts(), 0);
    }
    lab.sink.views.lock().unwrap().get_mut("a").unwrap().viewer = Some((
        "bot".into(),
        2,
        Arc::new(std::sync::atomic::AtomicU64::new(2)),
    ));
    lab.deliver("a").await;
    assert_eq!(lab.state(&id), GithubCandidateState::Delivered);
    assert_eq!(header_count(&lab.last_request()), 1);
}

// Given: a view that names one project, a candidate row that names another, and a lead in the
//        row's project
// When: the candidate is delivered, or the view moves only between reservation and adoption
// Then: nothing is reserved or shown and no receipt exists
#[tokio::test]
async fn candidate_row_of_another_project_than_the_view_is_never_delivered() {
    let mut lab = Lab::new().await;
    let id = lab.propose("a", 1);
    let requests = lab.requests().len();
    let project_of_view = |project: &str| {
        lab.sink
            .views
            .lock()
            .unwrap()
            .get_mut("a")
            .unwrap()
            .project_key = project.into();
    };

    project_of_view("/a");
    assert_eq!(
        lab.drive("a").await,
        Held(CandidateHold::WaitsForOwner),
        "before the reservation"
    );
    project_of_view(&lab.project);

    let moved: [fn(&mut Option<GithubDeliveryView>); 2] = [
        |view| view.as_mut().unwrap().project_key = "/a".into(),
        |view| view.as_mut().unwrap().intake_thread = "another-thread".into(),
    ];
    for hook in moved {
        lab.sink.on_call(2, hook);
        assert_eq!(
            lab.drive("a").await,
            Nacked(CandidateNack::Stale),
            "before the adoption"
        );
    }

    assert_eq!(lab.state(&id), GithubCandidateState::Queued);
    assert_eq!(lab.presented("a"), 0);
    assert_eq!(lab.receipts(), 0);
    assert_eq!(lab.requests().len(), requests);
    lab.deliver("a").await;
    assert_eq!(header_count(&lab.last_request()), 1);
}

// Given: two bindings with one lead; the first cannot deliver: its budget row is damaged, or its
//        candidate belongs to another project
// When: one scheduling pass runs for the lead
// Then: the second binding's candidate is delivered all the same
#[tokio::test]
async fn binding_a_budget_damage_or_project_mismatch_does_not_block_binding_b() {
    for damaged_budget in [true, false] {
        let mut lab = Lab::new().await;
        let mut first = lab.proposal("a", 1);
        if !damaged_budget {
            first.project_key = "/another/project".into();
        }
        let first = lab.propose_as(first);
        if damaged_budget {
            lab.f.sql(
                "PRAGMA ignore_check_constraints=ON; INSERT OR REPLACE INTO github_candidate_budget(binding_key,epoch,presented) VALUES('a','broken',0);",
            );
        }
        let second = lab.propose("b", 1);
        lab.f.runtime.schedule_github_candidates(LEAD_THREAD);
        lab.f.phase(lab.lead, AgentRunPhase::Waiting).await;
        assert_eq!(lab.state(&second), GithubCandidateState::Delivered);
        assert_eq!(lab.state(&first), GithubCandidateState::Queued);
        assert_eq!(header_count(&lab.last_request()), 1);
    }
}

// Given: five candidates of a binding shown to the lead without the owner acting, and a sixth
// When: the owner types into the lead
// Then: the binding's room starts again and the sixth is scheduled without another request
#[tokio::test]
async fn owner_input_resets_budget_and_schedules() {
    let mut lab = Lab::new().await;
    for n in 1..=5 {
        lab.propose("a", n);
        lab.deliver("a").await;
    }
    let sixth = lab.propose("a", 6);
    assert_eq!(lab.drive("a").await, Held(CandidateHold::UnattendedLimit));
    assert_eq!(lab.presented("a"), 5);

    let (release, held) = tokio::sync::oneshot::channel();
    *lab.f.model.hold_next.lock().unwrap() = Some(held);
    lab.f
        .runtime
        .record_lane_user_intervention(lab.lead, "prompt-1")
        .unwrap();
    lab.f.model.blocked.notified().await;
    assert_eq!(lab.state(&sixth), GithubCandidateState::Delivered);
    assert_eq!(lab.presented("a"), 1);
    release.send(()).unwrap();
}

// Given: a reservation another core left behind
// When: this core binds its delivery host
// Then: the candidate waits for the owner and its room stays spent
#[tokio::test]
async fn bind_settles_other_core_reservations_as_held() {
    let lab = Lab::new().await;
    let id = lab.propose("a", 1);
    let reservation = lab
        .handle()
        .reserve_github_candidate(GithubCandidateClaim {
            binding_key: "a".into(),
            lead_thread: LEAD_THREAD.into(),
            project_key: lab.project.clone(),
            intake_thread: intake_thread("a"),
            core_epoch: "dead-core".into(),
            expect: lab.expect("a"),
            viewer_fence: None,
            repos: vec![REPO.into()],
            ignore: Vec::new(),
            blocked: Vec::new(),
            viewer_login: None,
            now_ns: 1,
        })
        .unwrap();
    assert!(matches!(
        reservation.result,
        GithubCandidateReserve::Reserved(_)
    ));
    let host = lab
        .f
        .runtime
        .shared
        .lanes
        .delivery
        .host
        .lock()
        .unwrap()
        .take()
        .unwrap();
    if let Some(worker) = lab.f.runtime.bind_lane_delivery_host(host) {
        worker.abort();
    }
    assert_eq!(lab.state(&id), GithubCandidateState::Queued);
    assert_eq!(lab.presented("a"), 1);
    assert_eq!(lab.drive("a").await, Empty);
    lab.handle()
        .note_github_lead_intervention(LEAD_THREAD.into())
        .unwrap();
    assert_eq!(lab.drive("a").await, Delivered);
}

// Given: an adoption that commits while its acknowledgement is lost, and a route that moves before
//        the runtime can ask
// When: the lead goes on
// Then: the candidate is in its history once, the row stays retired, and later saves succeed
#[tokio::test]
async fn commit_then_route_change_then_lost_ack_appends_once_next_snapshot_saves() {
    let mut lab = Lab::new().await;
    let id = lab.propose("a", 1);
    let (handle, project) = (lab.handle(), lab.project.clone());
    lab.f
        .runtime
        .shared
        .lanes
        .delivery
        .github_candidates
        .lose_next_acknowledgement(move || observe(&handle, &project, "another-lead", "moved"));
    lab.deliver("a").await;
    assert_eq!(lab.state(&id), GithubCandidateState::Retired);
    lab.turn("after the loss").await;
    let saved = lab.saved().record.messages_json;
    assert_eq!(header_count(&saved), 1);
    assert!(saved.contains("after the loss"));
    assert_eq!(header_count(&lab.last_request()), 1);
    assert_eq!(lab.receipts(), 1);
    assert_eq!(lab.drive("a").await, Empty);
}

// Given: a history with a value the save redacts, and a lost acknowledgement
// When: the candidate is adopted and the lead goes on
// Then: it is adopted once, without reading the saved history back, and later saves succeed
#[tokio::test]
async fn lost_ack_after_save_time_redaction_adopts_once_and_next_save_succeeds() {
    let mut lab = Lab::new().await;
    // Built here so that no token-shaped text is in the source. It goes in as the model's own
    // text: an owner's input or a tool argument with a credential is refused outright.
    let credential = format!("gh{}_{}", "p", "a".repeat(36));
    lab.f.model.next_tools.lock().unwrap().insert(
        lab.lead.to_string(),
        ContentBlock::Text {
            text: credential.clone(),
        },
    );
    lab.turn("say it").await;
    assert!(!lab.saved().record.messages_json.contains(&credential));
    assert!(
        lab.last_request().contains(&credential),
        "the history in memory differs from the saved one"
    );
    lab.f
        .runtime
        .shared
        .lanes
        .delivery
        .github_candidates
        .lose_next_acknowledgement(|| {});
    let id = lab.propose("a", 1);
    lab.deliver("a").await;
    lab.turn("after the loss").await;
    assert_eq!(header_count(&lab.saved().record.messages_json), 1);
    assert!(lab.saved().record.messages_json.contains("after the loss"));
    assert_eq!(lab.state(&id), GithubCandidateState::Delivered);
}

// Given: a lost acknowledgement, and another writer that saves the same body before the runtime
//        goes on
// When: the lead saves again
// Then: the save conflicts with the other revision instead of replacing it
#[tokio::test]
async fn interposed_same_body_revision_makes_next_save_revision_conflict() {
    let mut lab = Lab::new().await;
    let id = lab.propose("a", 1);
    let (handle, runtime, lead) = (lab.handle(), lab.f.runtime.clone(), lab.lead);
    let (revision, interposed) = std::sync::mpsc::channel();
    lab.f
        .runtime
        .shared
        .lanes
        .delivery
        .github_candidates
        .lose_next_acknowledgement(move || {
            let store = runtime.shared.run_store.get().unwrap();
            let bundle = store.restore_bundle(lead).unwrap().unwrap();
            replace_snapshot(&handle, &bundle);
            revision.send(bundle.snapshot_revision + 1).unwrap();
        });
    let bus = lab.f.runtime.shared.bus.clone();
    let mut events = bus.subscribe();
    lab.deliver("a").await;
    let failed = drain(&bus, &mut events)
        .await
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code
                    == event_bus::event::diagnostic_codes::CONTEXT_SNAPSHOT_FAILED =>
            {
                Some(diagnostic.detail)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    // A snapshot revision conflict reaches the runtime as this storage error.
    let conflict = storage::StorageError::StaleMutation.to_string();
    assert!(
        failed.iter().any(|detail| detail.contains(&conflict)),
        "{failed:?}"
    );
    assert_eq!(
        lab.saved().snapshot_revision,
        interposed.try_recv().unwrap(),
        "the other writer's revision stands"
    );
    assert_eq!(lab.state(&id), GithubCandidateState::Delivered);
}

// Given: a resume record that cannot be updated once the adoption has committed
// When: the candidate is delivered
// Then: the commit stands: the candidate is delivered and saved once
#[tokio::test]
async fn intent_after_commit_is_committed() {
    let lab = Lab::new().await;
    let id = lab.propose("a", 1);
    lab.f.sql(&format!(
        "CREATE TRIGGER fail_intent BEFORE UPDATE ON resume_intents WHEN NEW.run_id = '{}' AND EXISTS(SELECT 1 FROM github_candidate_receipts) BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;",
        lab.lead
    ));
    let bus = lab.f.runtime.shared.bus.clone();
    let mut events = bus.subscribe();
    assert_eq!(lab.drive("a").await, Delivered);
    lab.f.sql("DROP TRIGGER fail_intent;");
    assert_eq!(lab.state(&id), GithubCandidateState::Delivered);
    assert_eq!(header_count(&lab.saved().record.messages_json), 1);
    let codes = diagnostic_codes(&drain(&bus, &mut events).await);
    assert!(
        !codes.iter().any(|code| code == "github_candidate_nacked"),
        "{codes:?}"
    );
}

// Given: a lead that took a candidate
// When: it reads its own history with the thread tools
// Then: the candidate's message is labelled `github_candidate`, not the owner's
#[tokio::test]
async fn history_tools_label_github_candidate_never_user() {
    let mut lab = Lab::new().await;
    lab.propose("a", 1);
    lab.deliver("a").await;
    lab.f.model.next_tools.lock().unwrap().insert(
        lab.lead.to_string(),
        ContentBlock::ToolUse {
            id: "call-history".into(),
            name: "thread_read".into(),
            input: serde_json::json!({
                "thread": LEAD_THREAD, "view": "messages", "max_bytes": 16384
            }),
        },
    );
    lab.turn("read your history").await;
    let requests = lab.requests();
    let read = requests
        .last()
        .unwrap()
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "call-history" => match content.as_slice() {
                [providers::ToolResultContent::Text { text }] => Some(text.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("the history was read");
    assert_eq!(
        read.matches(r#""role":"github_candidate""#).count(),
        1,
        "{read}"
    );
}

// Given: a lead with a receipt, and a runtime with and without a delivery sink
// When: its saved history is read with its provenance, without it, and with the receipts
//       unreadable
// Then: with a sink the history needs its provenance and a failed lookup refuses it; without one
//       no GitHub receipt is looked up at all
#[tokio::test]
async fn lead_with_receipt_requires_readable_provenance_and_only_a_sink_looks_it_up() {
    let mut lab = Lab::new().await;
    lab.propose("a", 1);
    lab.deliver("a").await;
    let store = lab.f.runtime.shared.run_store.get().unwrap();
    let (lead, json) = (lab.lead.to_string(), lab.saved().record.messages_json);
    let shown = store
        .notice_messages(&lead, &json, Some(&lab.f.runtime))
        .unwrap();
    assert_eq!(
        shown.into_values().collect::<Vec<_>>(),
        [crate::run_store::NoticeKind::GithubCandidate]
    );

    lab.f
        .sql("PRAGMA foreign_keys=OFF; DELETE FROM run_context_provenance;");
    assert!(
        store
            .notice_messages(&lead, &json, Some(&lab.f.runtime))
            .is_err()
    );

    lab.f.sql("DROP TABLE github_candidate_receipts;");
    assert!(
        store
            .notice_messages(&lead, &json, Some(&lab.f.runtime))
            .is_err(),
        "a failed lookup is not `not received`"
    );
    assert!(
        store
            .notice_messages(&lead, &json, None)
            .unwrap()
            .is_empty(),
        "without a sink the missing table is never touched"
    );
}

// Given: a receipt whose lead run no longer reads, and a lost sidecar
// When: histories are read
// Then: only that run's history is refused, and the damage is reported
#[tokio::test]
async fn damaged_lead_run_id_with_missing_sidecar_refuses_only_that_history() {
    let mut lab = Lab::new().await;
    let lane = lab.f.lane(lab.lead, "plain-history").await;
    lab.propose("a", 1);
    lab.deliver("a").await;
    let store = lab.f.runtime.shared.run_store.get().unwrap();
    let lead = lab.lead.to_string();
    let json = lab.saved().record.messages_json;
    let plain = store.restore_bundle(lane.root_run_id).unwrap().unwrap();
    lab.f.sql(
        "PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON; \
         DROP TRIGGER github_candidate_receipts_kept; \
         UPDATE github_candidate_receipts SET lead_run_id = X'00'; \
         DELETE FROM run_context_provenance;",
    );
    let bus = lab.f.runtime.shared.bus.clone();
    let mut events = bus.subscribe();
    assert!(
        store
            .notice_messages(&lead, &json, Some(&lab.f.runtime))
            .is_err()
    );
    let codes = diagnostic_codes(&drain(&bus, &mut events).await);
    assert!(
        codes
            .iter()
            .any(|code| code == "github_candidate_receipt_unreadable"),
        "{codes:?}"
    );
    assert!(
        store
            .notice_messages(
                &lane.root_run_id.to_string(),
                &plain.record.messages_json,
                Some(&lab.f.runtime)
            )
            .unwrap()
            .is_empty()
    );
}

async fn call(tool: &dyn Tool, run: RunId, thread: &str, args: serde_json::Value) -> ToolResult {
    let context = ToolExecutionContext {
        run_id: run.to_string(),
        thread_id: Some(thread.to_owned()),
        ..ToolExecutionContext::default()
    };
    tool.execute_with_context(&context, args).await.unwrap()
}

impl Lab {
    fn tool_host(&self) -> Arc<ToolHost> {
        Arc::new(ToolHost {
            handle: self.handle(),
            proposal: Mutex::new(None),
            reads: Mutex::default(),
            proposals: AtomicUsize::new(0),
        })
    }

    /// The intake configuration of binding `a` as the host would compose it now.
    pub(super) fn intake_config(&self) -> RunConfig {
        RunConfig {
            purpose: crate::RunPurpose::GithubIntake {
                generation: config::GithubGeneration::from_u64(self.expect("a").generation),
            },
            ..github_config()
        }
    }

    /// The live intake root of binding `a`.
    pub(super) async fn intake(&mut self, authority: Arc<Authority>) -> RunId {
        self.f.runtime.declare_github_intake(authority);
        let config = self.intake_config();
        let intake = self
            .f
            .runtime
            .delegate_chat(INTAKE_THREAD, Role::Orchestrator, "triage".into(), config)
            .unwrap();
        self.f.phase(intake, AgentRunPhase::Waiting).await;
        intake
    }
}

const UNAVAILABLE: &str = r#"{"status":"unavailable"}"#;

// Given: a live intake and a waiting lead
// When: the intake proposes an item; others try to
// Then: only the current intake reaches the host, and a new candidate is on its way to the lead
//       without another request
#[tokio::test]
async fn propose_by_the_current_intake_only_and_a_queued_one_schedules_delivery() {
    let mut lab = Lab::new().await;
    let authority = Arc::new(Authority(AtomicBool::new(true)));
    let intake = lab.intake(authority.clone()).await;
    let host = lab.tool_host();
    let tool = GithubProposeTool::new();
    assert!(tool.bind(&lab.f.runtime, host.clone()));
    let args = serde_json::json!({"repo": "O/R", "kind": "issue", "number": 1, "summary": "look"});

    for (run, thread) in [
        (lab.lead, LEAD_THREAD),
        (lab.lead, INTAKE_THREAD),
        (intake, LEAD_THREAD),
    ] {
        let result = call(&tool, run, thread, args.clone()).await;
        assert_eq!(result.content, UNAVAILABLE, "{run} {thread}");
    }
    authority.0.store(false, Ordering::SeqCst);
    let result = call(&tool, intake, INTAKE_THREAD, args.clone()).await;
    assert_eq!(result.content, UNAVAILABLE);
    authority.0.store(true, Ordering::SeqCst);
    assert_eq!(host.proposals.load(Ordering::SeqCst), 0);

    let proposal = lab.proposal("a", 1);
    let id = proposal.candidate_id.clone();
    *host.proposal.lock().unwrap() = Some(proposal);
    let result = call(&tool, intake, INTAKE_THREAD, args).await;
    assert_eq!(
        result.content,
        serde_json::json!({"status": "queued", "candidate_id": id}).to_string()
    );
    lab.f.phase(lab.lead, AgentRunPhase::Waiting).await;
    assert_eq!(lab.state(&id), GithubCandidateState::Delivered);
}

// Given: a lead that took a candidate, and other runs
// When: each calls `intake_read` for it
// Then: only that lead's own root reads it, and only while the route holds
#[tokio::test]
async fn intake_read_refuses_child_lane_intake_fork_or_other_run() {
    let mut lab = Lab::new().await;
    let lane = lab.f.lane(lab.lead, "reader-lane").await;
    let intake = lab.intake(Arc::new(Authority(AtomicBool::new(true)))).await;
    let other = lab
        .f
        .runtime
        .delegate_chat(
            "another-root",
            Role::Orchestrator,
            "hi".into(),
            lab.host.target.authority.clone(),
        )
        .unwrap();
    lab.f.phase(other, AgentRunPhase::Waiting).await;
    let child = lab
        .f
        .runtime
        .delegate_background_as_child(lab.lead, Role::Worker, "child", RunConfig::default())
        .unwrap();
    lab.f.runtime.wait(child).await.unwrap();
    let id = lab.propose("a", 1);
    assert_eq!(lab.drive("a").await, Delivered);
    let host = lab.tool_host();
    let tool = IntakeReadTool::new();
    assert!(tool.bind(&lab.f.runtime, host.clone()));
    let args = serde_json::json!({ "candidate_id": id });

    for (run, thread) in [
        (child, LEAD_THREAD),
        (lane.root_run_id, lane.thread_id.as_str()),
        (intake, INTAKE_THREAD),
        (other, "another-root"),
        (lab.lead, "another-root"),
        (other, LEAD_THREAD),
    ] {
        let result = call(&tool, run, thread, args.clone()).await;
        assert_eq!(result.content, UNAVAILABLE, "{run} {thread}");
    }
    assert!(host.reads.lock().unwrap().is_empty());

    let result = call(&tool, lab.lead, LEAD_THREAD, args.clone()).await;
    assert_eq!(result.content, READ_LINE);
    let caller = host.reads.lock().unwrap()[0].clone();
    assert_eq!(
        (
            caller.run,
            caller.thread.as_str(),
            caller.binding_key.as_str()
        ),
        (lab.lead, LEAD_THREAD, "a")
    );
    assert_eq!(caller.intake_thread, INTAKE_THREAD);
    assert!(caller.live.is_live());

    lab.observe("another-lead", "moved");
    assert!(!caller.live.is_live());
    let result = call(&tool, lab.lead, LEAD_THREAD, args).await;
    assert_eq!(result.content, UNAVAILABLE);
    assert_eq!(host.reads.lock().unwrap().len(), 1);
}
