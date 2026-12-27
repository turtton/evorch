//! Scenarios S1 to S15 of the cap judgment, and a small exhaustive enumeration. After every
//! step the usage is compared with an independent recount of what the book holds.

use std::collections::{BTreeMap, BTreeSet};

use super::*;

const QUEUE: CloudAtCap = CloudAtCap::Queue;
const REFUSE: CloudAtCap = CloudAtCap::Refuse;

/// Settings a test can change. A project without an entry has the user's limit; `None` is a
/// project whose settings are not usable.
#[derive(Debug, Clone)]
struct FixedLimits {
    user: Limit,
    projects: BTreeMap<ProjectKey, Option<Limit>>,
}

impl FixedLimits {
    fn new(max: u32, at_cap: CloudAtCap) -> Self {
        Self {
            user: Limit { max, at_cap },
            projects: BTreeMap::new(),
        }
    }

    fn set(mut self, project: &str, max: u32, at_cap: CloudAtCap) -> Self {
        self.projects
            .insert(p(project), Some(Limit { max, at_cap }));
        self
    }
}

impl CapLimits for FixedLimits {
    fn user(&self) -> Limit {
        self.user
    }

    fn project(&self, project: &ProjectKey) -> Result<Limit, LimitsUnavailable> {
        self.projects
            .get(project)
            .copied()
            .unwrap_or(Some(self.user))
            .ok_or(LimitsUnavailable)
    }
}

/// Counts the snapshot the long way: every entry as a text key and its project, then the
/// distinct keys.
fn recount(snapshot: &CapSnapshot) -> Usage {
    let env_key = |env: &EnvKey| format!("env {:?} {}", env.provider, env.name.as_str());
    let mut entries: Vec<(String, Option<ProjectKey>)> = Vec::new();
    let project = |attribution: &Attribution| match attribution {
        Attribution::Project(project) => Some(project.clone()),
        Attribution::Uncertain => None,
    };
    for (id, obligation) in &snapshot.obligations {
        if let StartState::InFlight | StartState::Unknown = obligation.state {
            let key = match &obligation.env {
                Some(env) => env_key(env),
                None => format!("obligation {id:?}"),
            };
            entries.push((key, project(&obligation.attribution)));
        }
    }
    for (key, attribution) in &snapshot.running {
        let key = match key {
            RunKey::Env(env) => env_key(env),
            RunKey::Opaque(token) => format!("opaque {token:?}"),
        };
        entries.push((key, project(attribution)));
    }
    for (id, request) in &snapshot.reservations {
        match request {
            Request::Lane { project, env, .. } => {
                entries.push((env_key(env), Some(project.clone())));
            }
            Request::Build { project } => {
                entries.push((format!("build {id:?}"), Some(project.clone())));
            }
        }
    }
    let total: BTreeSet<&String> = entries.iter().map(|(key, _)| key).collect();
    let owned: BTreeSet<(&ProjectKey, &String)> = entries
        .iter()
        .filter_map(|(key, project)| project.as_ref().map(|project| (project, key)))
        .collect();
    let mut projects = BTreeMap::new();
    for (project, _) in owned {
        *projects.entry(project.clone()).or_insert(0) += 1;
    }
    Usage {
        total: total.len(),
        projects,
    }
}

/// A book with its settings, checked against [`recount`] after every step.
struct Bench {
    book: CapBook,
    limits: FixedLimits,
}

impl Bench {
    fn new(limits: FixedLimits) -> Self {
        Self {
            book: CapBook::new(),
            limits,
        }
    }

    fn check(&self) {
        assert_eq!(self.book.usage(), recount(&self.book.snapshot()));
    }

    fn ask(&mut self, request: Request) -> Admission {
        let (admission, _) = self.book.request(request, &self.limits);
        self.check();
        admission
    }

    fn granted(&mut self, request: Request) -> ReservationId {
        match self.ask(request) {
            Admission::Granted(reservation) => reservation,
            other => panic!("not granted: {other:?}"),
        }
    }

    fn queued(&mut self, request: Request) -> TicketId {
        match self.ask(request) {
            Admission::Queued(ticket) => ticket,
            other => panic!("not queued: {other:?}"),
        }
    }

    fn apply(&mut self, events: Vec<Event>) -> Vec<Decision> {
        let decisions = self.book.apply(events, &self.limits).expect("events apply");
        self.check();
        decisions
    }

    /// The batch is rejected and leaves everything as it was.
    fn rejected(&mut self, events: Vec<Event>) -> EventError {
        let before = self.book.snapshot();
        let error = self
            .book
            .apply(events, &self.limits)
            .expect_err("events are rejected");
        assert_eq!(self.book.snapshot(), before);
        self.check();
        error
    }

    fn release(&mut self, reservation: ReservationId) -> Vec<Decision> {
        let decisions = self.book.release_reservation(reservation, &self.limits);
        self.check();
        decisions
    }

    fn reevaluate(&mut self) -> Vec<Decision> {
        let decisions = self.book.reevaluate(&self.limits);
        self.check();
        decisions
    }

    fn waive(&mut self, id: &ObligationId) -> Result<(WaiveReport, Vec<Decision>), WaiveError> {
        let result = self.book.waive(id, waiver(), &self.limits);
        self.check();
        result
    }

    /// Reserves a slot for `lane` and records its create as sent.
    fn start(&mut self, thread: &str, project: &str, name: &str) -> (OpRef, ReservationId) {
        let reservation = self.granted(lane(thread, project, name));
        let op = op(thread, 1);
        self.apply(vec![recorded(&op, project, name, reservation)]);
        (op, reservation)
    }

    fn total(&self) -> usize {
        self.book.usage().total
    }

    fn of(&self, project: &str) -> usize {
        self.book
            .usage()
            .projects
            .get(&p(project))
            .copied()
            .unwrap_or(0)
    }

    fn waiting(&self) -> Vec<TicketId> {
        self.book
            .snapshot()
            .tickets
            .iter()
            .map(|(ticket, _)| *ticket)
            .collect()
    }
}

fn t(name: &str) -> ThreadKey {
    ThreadKey(name.to_owned())
}

fn p(name: &str) -> ProjectKey {
    ProjectKey(name.to_owned())
}

fn env(name: &str) -> EnvKey {
    EnvKey {
        provider: CloudProviderKind::Fly,
        name: EnvironmentName::new(name).expect("valid name"),
    }
}

fn of_project(project: &str) -> Attribution {
    Attribution::Project(p(project))
}

fn lane(thread: &str, project: &str, name: &str) -> Request {
    Request::Lane {
        thread: t(thread),
        project: p(project),
        env: env(name),
    }
}

fn build(project: &str) -> Request {
    Request::Build {
        project: p(project),
    }
}

fn op(thread: &str, incarnation: u32) -> OpRef {
    OpRef {
        thread: t(thread),
        incarnation,
        op: OpId(1),
        kind: StartKind::Create,
    }
}

fn recorded(op: &OpRef, project: &str, name: &str, reservation: ReservationId) -> Event {
    Event::StartRecorded {
        op: op.clone(),
        env: env(name),
        attribution: of_project(project),
        reservation,
    }
}

fn restored(op: &OpRef, project: &str, name: &str) -> Event {
    Event::StartRestored {
        op: op.clone(),
        env: Some(env(name)),
        attribution: of_project(project),
    }
}

fn outcome(op: &OpRef, evidence: Evidence) -> Event {
    Event::StartOutcome {
        op: op.clone(),
        evidence,
    }
}

fn row(token: &str, name: Option<&str>) -> Event {
    Event::UnreadableRow {
        token: RowToken(token.to_owned()),
        env: name.map(env),
        attribution: Attribution::Uncertain,
    }
}

fn row_id(token: &str) -> ObligationId {
    ObligationId::Unreadable(RowToken(token.to_owned()))
}

fn running(name: &str, attribution: Attribution) -> Event {
    Event::Running {
        key: RunKey::Env(env(name)),
        attribution,
    }
}

fn not_running(name: &str) -> Event {
    Event::NotRunning {
        key: RunKey::Env(env(name)),
    }
}

fn waiver() -> Waiver {
    Waiver {
        by: HumanActor {
            surface: "gui".to_owned(),
            client: "client-1".to_owned(),
        },
        at_ns: 1,
    }
}

fn refused(ticket: TicketId) -> Decision {
    Decision::Refused {
        ticket,
        reason: Refusal::SettingsUnavailable,
    }
}

fn granted_ticket(decisions: &[Decision]) -> Vec<TicketId> {
    decisions
        .iter()
        .filter_map(|decision| match decision {
            Decision::Granted { ticket, .. } => Some(*ticket),
            _ => None,
        })
        .collect()
}

/// S1's end: cap 1, A's create of unknown outcome, A's reservation released.
fn unknown_create(at_cap: CloudAtCap) -> (Bench, OpRef) {
    let mut bench = Bench::new(FixedLimits::new(1, at_cap));
    let (op, reservation) = bench.start("a", "x", "env-a");
    bench.apply(vec![outcome(&op, Evidence::Unknown)]);
    bench.release(reservation);
    assert!(bench.book.snapshot().reservations.is_empty());
    (bench, op)
}

/// B cannot get a slot, whether the settings queue or refuse.
fn assert_no_slot_for_b(bench: &mut Bench) {
    let admission = bench.ask(lane("b", "x", "env-b"));
    match bench.limits.user.at_cap {
        CloudAtCap::Queue => assert!(matches!(admission, Admission::Queued(_)), "{admission:?}"),
        CloudAtCap::Refuse => assert_eq!(admission, Admission::Refused(Refusal::AtCap)),
    }
}

#[test]
fn s01_an_unknown_create_keeps_its_slot() {
    for at_cap in [QUEUE, REFUSE] {
        let (mut bench, _) = unknown_create(at_cap);
        assert_eq!(bench.total(), 1);
        assert_no_slot_for_b(&mut bench);
    }
}

#[test]
fn s02_closing_the_thread_frees_nothing() {
    for at_cap in [QUEUE, REFUSE] {
        let (mut bench, _) = unknown_create(at_cap);
        assert_eq!(
            bench.apply(vec![Event::ThreadClosed { thread: t("a") }]),
            []
        );
        assert_eq!(bench.total(), 1);
        assert_no_slot_for_b(&mut bench);
    }
}

#[test]
fn s03_a_name_gone_from_the_listing_keeps_the_obligation() {
    let (mut bench, _) = unknown_create(QUEUE);
    bench.apply(vec![not_running("env-a")]);
    assert_eq!(bench.total(), 1);
    assert_no_slot_for_b(&mut bench);
}

#[test]
fn s04_an_environment_that_appears_late_is_the_same_key() {
    let (mut bench, _) = unknown_create(QUEUE);
    bench.apply(vec![running("env-a", of_project("x"))]);
    assert_eq!((bench.total(), bench.of("x")), (1, 1));
    assert_no_slot_for_b(&mut bench);
}

#[test]
fn s05_unreadable_rows_are_obligations_and_no_evidence_of_running() {
    let mut bench = Bench::new(FixedLimits::new(4, QUEUE));
    bench.apply(vec![row("nameless", None), row("named", Some("env-a"))]);
    assert_eq!(bench.total(), 2);
    assert!(bench.book.snapshot().running.is_empty());

    bench.apply(vec![running("env-a", Attribution::Uncertain)]);
    assert_eq!(bench.total(), 2);

    let (report, _) = bench.waive(&row_id("named")).expect("unknown");
    assert!(report.still_counted);
    assert_eq!(bench.total(), 2);
    assert!(bench.book.holds_slot(&env("env-a")));

    let (report, _) = bench.waive(&row_id("nameless")).expect("unknown");
    assert!(!report.still_counted);
    assert_eq!(bench.total(), 1);
    assert_eq!(bench.book.snapshot().running.len(), 1);
}

#[test]
fn s06_a_waived_start_that_appears_late_counts_again() {
    let (mut bench, a) = unknown_create(QUEUE);
    let ticket = bench.queued(lane("b", "x", "env-b"));

    let other_generation = ObligationId::Start(op("a", 2));
    assert_eq!(bench.waive(&other_generation), Err(WaiveError::NotFound));
    let a = ObligationId::Start(a);
    let (report, decisions) = bench.waive(&a).expect("unknown");
    assert!(!report.still_counted);
    assert_eq!(granted_ticket(&decisions), [ticket]);
    assert!(!bench.book.holds_slot(&env("env-a")));
    assert_eq!(bench.waive(&a), Err(WaiveError::AlreadyWaived));

    let reservation = *bench
        .book
        .snapshot()
        .reservations
        .keys()
        .next()
        .expect("b's");
    let b = op("b", 1);
    bench.apply(vec![recorded(&b, "x", "env-b", reservation)]);
    assert_eq!(
        bench.waive(&ObligationId::Start(b)),
        Err(WaiveError::NotWaivable)
    );

    assert_eq!(bench.apply(vec![running("env-a", of_project("x"))]), []);
    assert_eq!(bench.total(), 2);
    assert!(bench.book.holds_slot(&env("env-a")));
    bench.queued(lane("c", "x", "env-c"));
}

#[test]
fn s06_waiving_leaves_a_running_environment_counted() {
    let (mut bench, a) = unknown_create(QUEUE);
    bench.apply(vec![running("env-a", of_project("x"))]);
    let before = bench.book.snapshot().running;
    let (report, _) = bench.waive(&ObligationId::Start(a)).expect("unknown");
    assert!(report.still_counted);
    assert_eq!(bench.book.snapshot().running, before);
    assert_eq!(bench.total(), 1);
}

#[test]
fn s06_an_outcome_after_a_waiver_still_applies() {
    for resolving in [Evidence::DefinitiveEffect, Evidence::ProvenNoOp] {
        let (mut bench, a) = unknown_create(QUEUE);
        let id = ObligationId::Start(a.clone());
        bench.waive(&id).expect("unknown");

        bench.apply(vec![outcome(&a, Evidence::Unknown)]);
        assert_eq!(bench.total(), 0, "the waiver stays");
        bench.apply(vec![outcome(&a, resolving)]);
        assert!(
            bench.book.snapshot().obligations.is_empty(),
            "{resolving:?}"
        );
        assert_eq!(
            bench.rejected(vec![outcome(&a, resolving)]),
            EventError::UnknownStart
        );
    }
}

#[test]
fn s06b_another_obligation_of_the_same_name_keeps_counting() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    let (first, reservation) = bench.start("a", "x", "env-a");
    let second = op("a", 2);
    bench.apply(vec![
        recorded(&second, "x", "env-a", reservation),
        outcome(&first, Evidence::Unknown),
        outcome(&second, Evidence::Unknown),
    ]);
    bench.release(reservation);
    let (report, _) = bench
        .waive(&ObligationId::Start(first))
        .expect("first is unknown");
    assert!(report.still_counted);
    assert_eq!(bench.total(), 1);
}

#[test]
fn s07_raising_the_cap_grants_and_lowering_it_revokes_nothing() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    bench.granted(lane("a", "x", "env-a"));
    let ticket = bench.queued(lane("b", "x", "env-b"));
    bench.limits.user.max = 2;
    assert_eq!(granted_ticket(&bench.reevaluate()), [ticket]);

    bench.limits.user.max = 1;
    let before = bench.book.snapshot();
    assert_eq!(bench.reevaluate(), []);
    assert_eq!(bench.book.snapshot(), before);
    assert_eq!(bench.total(), 2);
}

#[test]
fn s07_a_project_ceiling_holds_that_project_only() {
    let mut bench = Bench::new(FixedLimits::new(4, QUEUE).set("x", 1, QUEUE));
    bench.granted(lane("a", "x", "env-a"));
    bench.queued(lane("b", "x", "env-b"));
    bench.granted(lane("c", "y", "env-c"));
}

#[test]
fn s07_unusable_settings_refuse() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    bench.granted(lane("a", "x", "env-a"));
    let ticket = bench.queued(lane("b", "y", "env-b"));
    bench.limits.projects.insert(p("y"), None);
    assert_eq!(
        bench.ask(lane("c", "y", "env-c")),
        Admission::Refused(Refusal::SettingsUnavailable)
    );
    assert_eq!(bench.reevaluate(), [refused(ticket)]);
    assert_eq!(bench.waiting(), []);
}

#[test]
fn s07_waiting_requests_stay_when_the_settings_start_to_refuse() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    let reservation = bench.granted(lane("a", "x", "env-a"));
    let ticket = bench.queued(lane("b", "x", "env-b"));
    bench.limits.user.at_cap = REFUSE;
    assert_eq!(bench.reevaluate(), []);
    assert_eq!(bench.waiting(), [ticket]);
    assert_eq!(
        bench.ask(lane("c", "x", "env-c")),
        Admission::Refused(Refusal::AtCap)
    );
    assert_eq!(granted_ticket(&bench.release(reservation)), [ticket]);
}

#[test]
fn s07b_unusable_settings_refuse_behind_a_full_cap() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    bench.granted(lane("a", "x", "env-a"));
    let head = bench.queued(lane("b", "x", "env-b"));
    let behind = bench.queued(lane("c", "y", "env-c"));
    bench.limits.projects.insert(p("y"), None);
    assert_eq!(bench.reevaluate(), [refused(behind)]);
    assert_eq!(bench.waiting(), [head]);
}

#[test]
fn s08_a_build_waits_where_a_lane_is_refused() {
    let mut bench = Bench::new(FixedLimits::new(1, REFUSE));
    let a = bench.granted(lane("a", "x", "env-a"));
    let ticket = bench.queued(build("x"));
    assert_eq!(
        bench.ask(lane("b", "x", "env-b")),
        Admission::Refused(Refusal::AtCap)
    );

    let decisions = bench.release(a);
    let [
        Decision::Granted {
            ticket: granted,
            reservation,
        },
    ] = decisions[..]
    else {
        panic!("the build is granted: {decisions:?}");
    };
    assert_eq!(granted, ticket);
    assert_eq!((bench.total(), bench.of("x")), (1, 1));
    assert_eq!(
        bench.ask(lane("c", "x", "env-c")),
        Admission::Refused(Refusal::AtCap)
    );
    bench.release(reservation);
    bench.granted(lane("c", "x", "env-c"));
}

#[test]
fn s09_waiting_for_a_template_or_a_ticket_counts_nothing() {
    // A lane that waits for a template has asked for nothing yet.
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    bench.granted(build("x"));
    assert_eq!(bench.total(), 1);
    bench.queued(lane("a", "x", "env-a"));
    bench.queued(build("x"));
    assert_eq!((bench.total(), bench.of("x")), (1, 1));
}

#[test]
fn s10_one_environment_is_one_key() {
    let mut bench = Bench::new(FixedLimits::new(4, QUEUE));
    bench.start("a", "x", "env-a");
    bench.apply(vec![running("env-a", of_project("x"))]);
    assert_eq!((bench.total(), bench.of("x")), (1, 1));

    bench.apply(vec![running("env-b", Attribution::Uncertain)]);
    assert_eq!((bench.total(), bench.of("x")), (2, 1));

    // The same name at another provider is another environment.
    bench.apply(vec![Event::Running {
        key: RunKey::Env(EnvKey {
            provider: CloudProviderKind::Local,
            ..env("env-a")
        }),
        attribution: of_project("x"),
    }]);
    assert_eq!((bench.total(), bench.of("x")), (3, 2));
}

#[test]
fn s10b_taking_over_an_unattributed_key_counts_for_the_project() {
    for at_cap in [QUEUE, REFUSE] {
        let mut bench = Bench::new(FixedLimits::new(2, at_cap).set("x", 1, at_cap));
        bench.apply(vec![
            running("env-a", of_project("x")),
            running("env-b", Attribution::Uncertain),
        ]);
        let admission = bench.ask(lane("b", "x", "env-b"));
        match at_cap {
            CloudAtCap::Queue => {
                assert!(matches!(admission, Admission::Queued(_)), "{admission:?}");
                // The project's ticket is skipped, not the end of the queue.
                bench.granted(lane("c", "y", "env-b"));
            }
            CloudAtCap::Refuse => assert_eq!(admission, Admission::Refused(Refusal::AtCap)),
        }
        assert_eq!((bench.total(), bench.of("x")), (2, 1));
    }
}

#[test]
fn s11_environments_of_no_known_project_fill_the_user_cap() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    bench.apply(vec![
        running("env-a", Attribution::Uncertain),
        Event::Running {
            key: RunKey::Opaque(EvidenceToken("observation".to_owned())),
            attribution: Attribution::Uncertain,
        },
    ]);
    assert_eq!((bench.total(), bench.of("x")), (2, 0));
    bench.queued(lane("a", "x", "env-b"));
    bench.queued(build("x"));
}

#[test]
fn s11b_a_counted_name_gets_nothing_over_a_lowered_cap() {
    for at_cap in [QUEUE, REFUSE] {
        let mut bench = Bench::new(FixedLimits::new(2, at_cap));
        bench.apply(vec![
            running("env-a", of_project("x")),
            running("env-b", of_project("x")),
        ]);
        bench.limits.user.max = 1;
        let admission = bench.ask(lane("a", "x", "env-a"));
        match at_cap {
            CloudAtCap::Queue => {
                assert!(matches!(admission, Admission::Queued(_)), "{admission:?}");
            }
            CloudAtCap::Refuse => assert_eq!(admission, Admission::Refused(Refusal::AtCap)),
        }
        assert!(bench.book.snapshot().reservations.is_empty());
    }
}

#[test]
fn s12_a_request_of_a_full_project_is_skipped() {
    let mut bench = Bench::new(FixedLimits::new(3, QUEUE).set("x", 1, QUEUE));
    bench.granted(lane("a", "x", "env-a"));
    let skipped = bench.queued(lane("b", "x", "env-b"));
    bench.granted(lane("c", "y", "env-c"));
    assert_eq!(bench.waiting(), [skipped]);
}

#[test]
fn s12_the_full_user_cap_ends_the_pass() {
    let mut bench = Bench::new(FixedLimits::new(2, QUEUE).set("x", 1, QUEUE));
    bench.granted(lane("a", "x", "env-a"));
    let c = bench.granted(lane("c", "y", "env-c"));
    // Over x's ceiling only: skipped.
    let skipped = bench.queued(lane("b", "x", "env-c"));
    let head = bench.queued(lane("d", "y", "env-d"));
    // Would fit, its environment being counted already, but does not pass the head.
    let behind = bench.queued(lane("e", "y", "env-c"));
    assert_eq!(bench.reevaluate(), []);
    assert_eq!(bench.waiting(), [skipped, head, behind]);
    assert_eq!(granted_ticket(&bench.release(c)), [head]);
}

#[test]
fn s13_one_request_per_thread_and_tickets_can_be_withdrawn() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    bench.granted(lane("a", "x", "env-a"));
    let duplicate = Admission::Refused(Refusal::Duplicate);
    assert_eq!(bench.ask(lane("a", "x", "env-a2")), duplicate);
    let ticket = bench.queued(lane("b", "x", "env-b"));
    assert_eq!(bench.ask(lane("b", "x", "env-b")), duplicate);

    assert!(bench.book.cancel(ticket));
    assert!(!bench.book.cancel(ticket));
    let again = bench.queued(lane("b", "x", "env-b"));
    assert_eq!(
        bench.apply(vec![Event::ThreadClosed { thread: t("b") }]),
        [Decision::Cancelled { ticket: again }]
    );
    assert_eq!(bench.waiting(), []);
    assert_eq!(bench.total(), 1);
}

#[test]
fn s13_a_rejected_batch_changes_nothing() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    bench.granted(lane("a", "x", "env-a"));
    bench.queued(lane("b", "x", "env-b"));
    let error = bench.rejected(vec![
        running("env-z", Attribution::Uncertain),
        Event::ThreadClosed { thread: t("b") },
        outcome(&op("nobody", 1), Evidence::DefinitiveEffect),
    ]);
    assert_eq!(error, EventError::UnknownStart);
}

#[test]
fn s13b_a_new_start_must_match_its_reservation() {
    let mut bench = Bench::new(FixedLimits::new(4, QUEUE));
    let lane_slot = bench.granted(lane("a", "x", "env-a"));
    let build_slot = bench.granted(build("x"));
    let start = |thread, env, attribution, reservation| Event::StartRecorded {
        op: op(thread, 1),
        env,
        attribution,
        reservation,
    };
    let local = EnvKey {
        provider: CloudProviderKind::Local,
        ..env("env-a")
    };
    let mismatches = [
        (
            "thread",
            start("b", env("env-a"), of_project("x"), lane_slot),
        ),
        ("provider", start("a", local, of_project("x"), lane_slot)),
        ("name", start("a", env("env-b"), of_project("x"), lane_slot)),
        (
            "project",
            start("a", env("env-a"), of_project("y"), lane_slot),
        ),
        (
            "uncertain",
            start("a", env("env-a"), Attribution::Uncertain, lane_slot),
        ),
        (
            "build",
            start("a", env("env-a"), of_project("x"), build_slot),
        ),
        (
            "missing",
            start("a", env("env-a"), of_project("x"), ReservationId(999)),
        ),
    ];
    for (what, mismatch) in mismatches {
        let error = bench.rejected(vec![running("env-z", Attribution::Uncertain), mismatch]);
        assert_eq!(error, EventError::ReservationMismatch, "{what}");
    }

    let a = op("a", 1);
    let record = recorded(&a, "x", "env-a", lane_slot);
    bench.apply(vec![record.clone(), record.clone()]);
    bench.apply(vec![outcome(&a, Evidence::Unknown)]);
    bench.release(lane_slot);
    let held = bench.book.snapshot();
    bench.apply(vec![record]);
    assert_eq!(bench.book.snapshot(), held);
    assert_eq!(
        bench.rejected(vec![recorded(&a, "x", "env-b", lane_slot)]),
        EventError::ConflictingObligation
    );
    assert_eq!(
        bench.rejected(vec![restored(&a, "y", "env-a")]),
        EventError::ConflictingObligation
    );
}

#[test]
fn s13c_a_restored_waiver_follows_the_rules_of_waive() {
    let mut bench = Bench::new(FixedLimits::new(4, QUEUE));
    let (a, _) = bench.start("a", "x", "env-a");
    bench.apply(vec![row("row", Some("env-b")), row("other", None)]);
    let restore = |id, waiver| Event::WaiverRestored { id, waiver };

    let in_flight = restore(ObligationId::Start(a), waiver());
    assert_eq!(
        bench.rejected(vec![in_flight]),
        EventError::Waiver(WaiveError::NotWaivable)
    );
    assert_eq!(
        bench.rejected(vec![restore(row_id("gone"), waiver())]),
        EventError::Waiver(WaiveError::NotFound)
    );

    bench.apply(vec![restore(row_id("row"), waiver())]);
    let held = bench.book.snapshot();
    bench.apply(vec![
        restore(row_id("row"), waiver()),
        row("row", Some("env-b")),
    ]);
    assert_eq!(bench.book.snapshot(), held);
    assert_eq!(
        held.obligations[&row_id("other")].state,
        StartState::Unknown
    );

    let different = Waiver {
        at_ns: 2,
        ..waiver()
    };
    assert_eq!(
        bench.rejected(vec![restore(row_id("row"), different)]),
        EventError::Waiver(WaiveError::AlreadyWaived)
    );
    assert_eq!(
        bench.rejected(vec![row("row", Some("env-c"))]),
        EventError::ConflictingObligation
    );
}

#[test]
fn s14_no_slot_is_free_between_a_start_and_its_running_environment() {
    let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
    let (a, reservation) = bench.start("a", "x", "env-a");
    let ticket = bench.queued(lane("b", "x", "env-b"));
    let decisions = bench.apply(vec![
        outcome(&a, Evidence::DefinitiveEffect),
        running("env-a", of_project("x")),
    ]);
    assert_eq!(decisions, []);
    assert_eq!(bench.release(reservation), []);
    assert_eq!(bench.waiting(), [ticket]);
    assert_eq!(
        granted_ticket(&bench.apply(vec![not_running("env-a")])),
        [ticket]
    );
}

#[test]
fn s15_an_unknown_start_holds_its_slot_without_a_reservation() {
    let create = || unknown_create(QUEUE).0;
    let wake = || {
        let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
        let (create, first) = bench.start("a", "x", "env-a");
        bench.apply(vec![
            outcome(&create, Evidence::DefinitiveEffect),
            running("env-a", of_project("x")),
        ]);
        bench.release(first);
        bench.apply(vec![not_running("env-a")]);
        assert_eq!(bench.total(), 0);

        let second = bench.granted(lane("a", "x", "env-a"));
        let wake = OpRef {
            op: OpId(2),
            kind: StartKind::Wake,
            ..op("a", 1)
        };
        bench.apply(vec![
            recorded(&wake, "x", "env-a", second),
            outcome(&wake, Evidence::Unknown),
            not_running("env-a"),
        ]);
        bench.release(second);
        bench
    };
    let restart = || {
        let mut bench = Bench::new(FixedLimits::new(1, QUEUE));
        bench.apply(vec![restored(&op("a", 1), "x", "env-a")]);
        bench
    };
    for (path, mut bench) in [
        ("create", create()),
        ("wake", wake()),
        ("restart", restart()),
    ] {
        assert!(bench.book.snapshot().reservations.is_empty(), "{path}");
        assert_eq!((bench.total(), bench.of("x")), (1, 1), "{path}");
        let ticket = bench.queued(lane("b", "x", "env-b"));
        assert_eq!(bench.reevaluate(), [], "{path}");
        assert_eq!(bench.waiting(), [ticket], "{path}");
    }
}

#[test]
fn an_uncertain_observation_keeps_the_known_project() {
    let mut bench = Bench::new(FixedLimits::new(4, QUEUE));
    bench.apply(vec![running("env-a", of_project("x"))]);
    bench.apply(vec![running("env-a", Attribution::Uncertain)]);
    assert_eq!((bench.total(), bench.of("x")), (1, 1));
}

#[test]
fn a_later_project_replaces_the_observed_one() {
    let mut bench = Bench::new(FixedLimits::new(4, QUEUE));
    bench.apply(vec![running("env-a", of_project("x"))]);
    bench.apply(vec![running("env-a", of_project("y"))]);
    assert_eq!((bench.total(), bench.of("x"), bench.of("y")), (1, 0, 1));
}

#[test]
fn a_key_observed_again_after_it_stopped_starts_without_a_project() {
    let mut bench = Bench::new(FixedLimits::new(4, QUEUE));
    bench.apply(vec![running("env-a", of_project("x"))]);
    bench.apply(vec![not_running("env-a")]);
    bench.apply(vec![running("env-a", Attribution::Uncertain)]);
    assert_eq!((bench.total(), bench.of("x")), (1, 0));
}

/// The steps of the enumeration: lanes `a` and `b` of project `x`, lane `c` of project `y`,
/// one template build of `x`, and two generations of `a`.
#[derive(Debug, Clone, Copy)]
enum Step {
    RequestA,
    RequestB,
    RequestC,
    RequestBuild,
    ReleaseA,
    ReleaseBuild,
    RecordA(u32),
    UnknownA,
    StartedA,
    RestoreC,
    RunningB,
    StoppedA,
    WaiveA(u32),
    WaiveC,
    CloseA,
}

const STEPS: [Step; 16] = [
    Step::RequestA,
    Step::RequestB,
    Step::RequestC,
    Step::RequestBuild,
    Step::ReleaseA,
    Step::ReleaseBuild,
    Step::RecordA(1),
    Step::RecordA(2),
    Step::UnknownA,
    Step::StartedA,
    Step::RestoreC,
    Step::RunningB,
    Step::StoppedA,
    Step::WaiveA(1),
    Step::WaiveC,
    Step::CloseA,
];

fn reservation_of(snapshot: &CapSnapshot, wanted: Option<&str>) -> Option<ReservationId> {
    snapshot
        .reservations
        .iter()
        .find(|(_, request)| request.lane_thread().map(|thread| thread.0.as_str()) == wanted)
        .map(|(id, _)| *id)
}

/// The newest generation of `a` that has an open start.
fn open_start_of_a(snapshot: &CapSnapshot) -> Option<OpRef> {
    snapshot.obligations.keys().rev().find_map(|id| match id {
        ObligationId::Start(op) if op.thread == t("a") => Some(op.clone()),
        _ => None,
    })
}

/// What a step did beyond its events.
#[derive(Default)]
struct Effect {
    released: Option<ReservationId>,
    waived: Option<ObligationId>,
    granted: Vec<ReservationId>,
    /// Tickets granted by the pass; the request of this step is the last in the queue.
    granted_tickets: Vec<TicketId>,
    granted_own: bool,
}

impl Effect {
    fn decided(&mut self, decisions: &[Decision]) {
        for decision in decisions {
            if let Decision::Granted {
                ticket,
                reservation,
            } = *decision
            {
                self.granted.push(reservation);
                self.granted_tickets.push(ticket);
            }
        }
    }
}

/// Runs one step, or returns `None` if the step does not apply to the state.
fn run(book: &mut CapBook, limits: &FixedLimits, step: Step) -> Option<Effect> {
    let snapshot = book.snapshot();
    let mut effect = Effect::default();
    let request = match step {
        Step::RequestA => Some(lane("a", "x", "env-a")),
        Step::RequestB => Some(lane("b", "x", "env-b")),
        Step::RequestC => Some(lane("c", "y", "env-c")),
        Step::RequestBuild => Some(build("x")),
        _ => None,
    };
    if let Some(request) = request {
        let (admission, decisions) = book.request(request, limits);
        if let Admission::Granted(reservation) = admission {
            effect.granted.push(reservation);
            effect.granted_own = true;
        }
        effect.decided(&decisions);
        return Some(effect);
    }
    let events = match step {
        Step::ReleaseA | Step::ReleaseBuild => {
            let thread = matches!(step, Step::ReleaseA).then_some("a");
            let id = reservation_of(&snapshot, thread)?;
            effect.released = Some(id);
            effect.decided(&book.release_reservation(id, limits));
            return Some(effect);
        }
        Step::WaiveA(_) | Step::WaiveC => {
            let id = ObligationId::Start(match step {
                Step::WaiveA(generation) => op("a", generation),
                _ => op("c", 1),
            });
            let (_, decisions) = book.waive(&id, waiver(), limits).ok()?;
            effect.waived = Some(id);
            effect.decided(&decisions);
            return Some(effect);
        }
        Step::RecordA(generation) => {
            let reservation = reservation_of(&snapshot, Some("a"))?;
            vec![recorded(&op("a", generation), "x", "env-a", reservation)]
        }
        Step::UnknownA => vec![outcome(&open_start_of_a(&snapshot)?, Evidence::Unknown)],
        Step::StartedA => vec![
            outcome(&open_start_of_a(&snapshot)?, Evidence::DefinitiveEffect),
            running("env-a", of_project("x")),
        ],
        Step::RestoreC => vec![restored(&op("c", 1), "y", "env-c")],
        Step::RunningB => vec![running("env-b", Attribution::Uncertain)],
        Step::StoppedA => vec![not_running("env-a")],
        Step::CloseA => vec![Event::ThreadClosed { thread: t("a") }],
        Step::RequestA | Step::RequestB | Step::RequestC | Step::RequestBuild => return None,
    };
    effect.decided(&book.apply(events, limits).ok()?);
    Some(effect)
}

fn check_invariants(
    before: &CapSnapshot,
    book: &CapBook,
    limits: &FixedLimits,
    effect: &Effect,
    path: &[Step],
) {
    let after = book.snapshot();
    let usage = book.usage();
    // I3: the usage is the number of distinct keys. I4: tickets are no part of it.
    assert_eq!(usage, recount(&after), "{path:?}");

    // I2: reservations only go by their release and only come by a grant.
    let mut expected: BTreeSet<ReservationId> = before.reservations.keys().copied().collect();
    if let Some(released) = effect.released {
        expected.remove(&released);
    }
    for (id, request) in &before.reservations {
        if effect.released != Some(*id) {
            assert_eq!(after.reservations.get(id), Some(request), "{path:?}");
        }
    }
    expected.extend(&effect.granted);
    assert!(expected.iter().eq(after.reservations.keys()), "{path:?}");

    // I1: after a grant, the user's and the granted project's ceilings hold.
    for id in &effect.granted {
        let project = after.reservations[id].project();
        let limit = limits.project(project).expect("usable");
        assert!(!exceeds(usage.total, limits.user), "{path:?}");
        assert!(!exceeds(usage.projects[project], limit), "{path:?}");
    }

    // I5: in queue order, only a full project is passed over, until the user cap is full.
    let unbounded = Limit {
        max: u32::MAX,
        ..limits.user
    };
    let mut ended = false;
    for (ticket, request) in &after.tickets {
        let limit = limits.project(request.project()).expect("usable");
        let candidate = ReservationId(u64::MAX);
        let over_user = matches!(
            after.fit(candidate, request, limits.user, limit),
            Fit::OverUser
        );
        let over_project = matches!(
            after.fit(candidate, request, unbounded, limit),
            Fit::OverProject
        );
        if over_user {
            ended = true;
            if !over_project {
                // The pass ended here at the latest: nothing behind this ticket was granted.
                assert!(!effect.granted_own, "{path:?}");
                assert!(
                    effect.granted_tickets.iter().all(|other| other < ticket),
                    "{path:?}"
                );
            }
        } else if !over_project {
            assert!(ended, "a request that fits waits: {path:?}");
        }
    }

    // I6: a name with nothing but waived obligations holds no slot.
    for name in ["env-a", "env-b", "env-c"] {
        let env = env(name);
        let counted = after.obligations.values().any(|obligation| {
            obligation.env.as_ref() == Some(&env)
                && !matches!(obligation.state, StartState::Waived(_))
        }) || after.running.contains_key(&RunKey::Env(env.clone()))
            || after.reservations.values().any(|request| {
                matches!(request, Request::Lane { env: reserved, .. } if *reserved == env)
            });
        assert_eq!(book.holds_slot(&env), counted, "{path:?}");
    }

    // I7: a waiver changes nothing that runs and no other obligation.
    if let Some(waived) = &effect.waived {
        assert_eq!(before.running, after.running, "{path:?}");
        let mut others = before.obligations.clone();
        others.remove(waived);
        let mut kept = after.obligations.clone();
        kept.remove(waived);
        assert_eq!(others, kept, "{path:?}");
    }
}

fn enumerate(book: &CapBook, limits: &FixedLimits, path: &mut Vec<Step>, visited: &mut usize) {
    const LENGTH: usize = 4;
    for step in STEPS {
        let mut next = book.clone();
        let before = book.snapshot();
        let Some(effect) = run(&mut next, limits, step) else {
            continue;
        };
        path.push(step);
        *visited += 1;
        check_invariants(&before, &next, limits, &effect, path);
        if path.len() < LENGTH {
            enumerate(&next, limits, path, visited);
        }
        path.pop();
    }
}

#[test]
fn every_short_sequence_keeps_the_invariants() {
    for at_cap in [QUEUE, REFUSE] {
        // (user, x): a project ceiling is never above the user's; y has the user's.
        for (user, x) in [(1, 1), (2, 1), (2, 2)] {
            let limits = FixedLimits::new(user, at_cap).set("x", x, at_cap);
            let mut visited = 0;
            enumerate(&CapBook::new(), &limits, &mut Vec::new(), &mut visited);
            // Guards against steps that stop applying and leave nothing to check.
            assert!(visited > 5_000, "{visited}");
        }
    }
}
