use std::collections::BTreeSet;

use config::CloudProviderKind;
use storage::cloud_ledger::{
    CloudBinding, CloudBindingRead, CloudLedger, CloudOwnership, DestroyOrigin, DestroyOutcomeRead,
    DestroyRead, DestroyRecord, DestroyRequest, DestroyTarget, EndCause, EnvEnd, EnvEndRead, Epoch,
    Incarnation, IncarnationRead, LedgerNames, OutcomeRead, OutcomeRecord, ProviderTag,
    StartKindTag, StartOutcomeTag, StartRead, StartRecord,
};

use crate::cap::ThreadKey;
use crate::control::ownership::{EndedBy, Ownership, OwnershipTable, derive};
use crate::control::{AutoDestroyScope, Condition};

const THREAD: &str = "thread-1";
const NAME: &str = "env-1";

/// The rows one derivation reads.
struct Rows {
    ledger: CloudLedger,
    bindings: Vec<CloudBindingRead>,
    records: CloudOwnership,
}

impl Rows {
    /// A bound lane with its first incarnation and nothing else.
    fn incarnated() -> Self {
        Self {
            ledger: CloudLedger {
                bindings: Vec::new(),
                incarnations: vec![incarnation(THREAD, 1, ProviderTag::Local, NAME)],
                starts: Vec::new(),
                outcomes: Vec::new(),
                waivers: Vec::new(),
                unreadable_restores: Vec::new(),
            },
            bindings: vec![binding(None)],
            records: CloudOwnership {
                destroys: Vec::new(),
                destroy_outcomes: Vec::new(),
                ends: Vec::new(),
                names: LedgerNames::default(),
            },
        }
    }

    /// The same with a create that took effect.
    fn owned() -> Self {
        Self::incarnated().create(1, Some(StartOutcomeTag::Effect))
    }

    fn start(mut self, op_id: u64, kind: StartKindTag, name: &str) -> Self {
        self.ledger.starts.push(StartRead::Readable(StartRecord {
            op_id,
            thread_id: THREAD.into(),
            incarnation: 1,
            kind,
            provider: ProviderTag::Local,
            env_name: name.into(),
            project_key: "project".into(),
            epoch: Epoch(1),
            recorded_at_ns: 1,
        }));
        self
    }

    fn outcome(mut self, op_id: u64, outcome: StartOutcomeTag) -> Self {
        self.ledger
            .outcomes
            .push(OutcomeRead::Readable(OutcomeRecord {
                op_id,
                outcome,
                at_ns: 2,
            }));
        self
    }

    fn create(self, op_id: u64, outcome: Option<StartOutcomeTag>) -> Self {
        let rows = self.start(op_id, StartKindTag::Create, NAME);
        match outcome {
            Some(outcome) => rows.outcome(op_id, outcome),
            None => rows,
        }
    }

    fn destroy(mut self, provider: ProviderTag, name: &str) -> Self {
        self.records
            .destroys
            .push(DestroyRead::Readable(DestroyRecord {
                op_id: 10,
                provider,
                env_name: name.into(),
                target: DestroyTarget::Lane {
                    thread_id: THREAD.into(),
                    incarnation: 1,
                },
                origin: DestroyOrigin::LaneClose,
                epoch: Epoch(1),
                recorded_at_ns: 3,
            }));
        self
    }

    fn end(mut self, provider: ProviderTag, name: &str) -> Self {
        self.records.ends.push(EnvEndRead::Readable(EnvEnd {
            provider,
            env_name: name.into(),
            thread_id: THREAD.into(),
            incarnation: 1,
            cause: EndCause::Absent,
            epoch: Epoch(1),
            at_ns: 4,
        }));
        self
    }

    fn broken_destroy(
        mut self,
        thread: Option<&str>,
        provider: Option<ProviderTag>,
        name: Option<&str>,
    ) -> Self {
        self.records.destroys.push(DestroyRead::Unreadable {
            op_id: Some(11),
            thread_id: thread.map(str::to_owned),
            provider,
            env_name: name.map(str::to_owned),
        });
        self
    }

    fn broken_end(
        mut self,
        thread: Option<&str>,
        provider: Option<ProviderTag>,
        name: Option<&str>,
    ) -> Self {
        self.records.ends.push(EnvEndRead::Unreadable {
            thread_id: thread.map(str::to_owned),
            provider,
            env_name: name.map(str::to_owned),
        });
        self
    }

    fn closed(mut self) -> Self {
        self.bindings = vec![binding(Some(DestroyRequest {
            requested_at_ns: 5,
            close_id: "close".into(),
        }))];
        self
    }

    fn superseded(mut self) -> Self {
        self.ledger
            .incarnations
            .push(incarnation(THREAD, 2, ProviderTag::Local, "env-2"));
        self
    }

    fn broken_incarnation(mut self, thread: Option<&str>) -> Self {
        self.ledger.incarnations.push(IncarnationRead::Unreadable {
            thread_id: thread.map(str::to_owned),
        });
        self
    }

    fn derive(&self) -> OwnershipTable {
        derive(
            CloudProviderKind::Local,
            &self.ledger,
            &self.bindings,
            &self.records,
        )
    }

    fn state(&self) -> Ownership {
        self.derive().incarnations[&(thread(THREAD), 1)].state
    }
}

fn thread(id: &str) -> ThreadKey {
    ThreadKey(id.into())
}

fn incarnation(thread: &str, number: u32, provider: ProviderTag, name: &str) -> IncarnationRead {
    IncarnationRead::Readable(Incarnation {
        thread_id: thread.into(),
        incarnation: number,
        provider,
        env_name: name.into(),
        epoch: Epoch(1),
        created_at_ns: 1,
    })
}

fn binding(destroy: Option<DestroyRequest>) -> CloudBindingRead {
    CloudBindingRead::Bound(CloudBinding {
        thread_id: THREAD.into(),
        lane_id: "lane-1".into(),
        provider: ProviderTag::Local,
        project_key: "project".into(),
        bound_at_ns: 0,
        destroy,
    })
}

// S5
// Given: the rows of a lane that each rule of ownership applies to
// When: the table is derived
// Then: the earliest rule decides, only a create that took effect makes the lane own the
// environment, and rows of another provider say nothing about it
#[test]
fn ownership_follows_the_row_priority() {
    use Ownership::{Closed, Ended, Owned, Quarantined, Superseded, Unestablished, Unproven};
    use StartOutcomeTag::{Effect, NoOp, Unknown};

    let destroyed = Ended(EndedBy::DestroyRecorded);
    let ended = Ended(EndedBy::EndRecorded(EndCause::Absent));
    let unreadable = Ended(EndedBy::UnreadableRecord);
    let local = Some(ProviderTag::Local);
    let mut unreadable_binding = Rows::owned();
    unreadable_binding.bindings = vec![CloudBindingRead::Unreadable {
        thread_id: Some(THREAD.into()),
    }];
    let mut unreadable_outcome = Rows::incarnated().create(1, None);
    unreadable_outcome
        .ledger
        .outcomes
        .push(OutcomeRead::Unreadable { op_id: Some(1) });

    let cases = [
        // 1 to 3: ended.
        (
            "destroy",
            Rows::owned().destroy(ProviderTag::Local, NAME),
            destroyed,
        ),
        ("end", Rows::owned().end(ProviderTag::Local, NAME), ended),
        (
            "destroy before end and close",
            Rows::owned()
                .closed()
                .end(ProviderTag::Local, NAME)
                .destroy(ProviderTag::Local, NAME),
            destroyed,
        ),
        (
            "unreadable destroy",
            Rows::owned().broken_destroy(None, local, Some(NAME)),
            unreadable,
        ),
        (
            "unreadable end",
            Rows::owned().broken_end(None, local, Some(NAME)),
            unreadable,
        ),
        // 4: quarantined.
        ("unreadable binding", unreadable_binding, Quarantined),
        (
            "unreadable incarnation of the thread",
            Rows::owned().broken_incarnation(Some(THREAD)),
            Quarantined,
        ),
        (
            "destroy without a name",
            Rows::owned().broken_destroy(Some(THREAD), local, None),
            Quarantined,
        ),
        (
            "end without a name",
            Rows::owned().broken_end(Some(THREAD), local, None),
            Quarantined,
        ),
        (
            "destroy without a provider",
            Rows::owned().broken_destroy(Some(THREAD), None, Some(NAME)),
            Quarantined,
        ),
        (
            "quarantine before close",
            Rows::owned().closed().broken_incarnation(Some(THREAD)),
            Quarantined,
        ),
        // 5 and 6.
        ("closed", Rows::owned().closed(), Closed),
        (
            "close before a later incarnation",
            Rows::owned().closed().superseded(),
            Closed,
        ),
        ("superseded", Rows::owned().superseded(), Superseded),
        // 7 to 9: what the creates of the incarnation show.
        ("effect", Rows::owned(), Owned),
        (
            "no-op then effect",
            Rows::incarnated()
                .create(1, Some(NoOp))
                .create(2, Some(Effect)),
            Owned,
        ),
        (
            "fork that took effect",
            Rows::incarnated()
                .start(1, StartKindTag::Fork, NAME)
                .outcome(1, Effect),
            Owned,
        ),
        (
            "unknown then effect",
            Rows::incarnated()
                .create(1, Some(Unknown))
                .outcome(1, Effect),
            Owned,
        ),
        (
            "unknown",
            Rows::incarnated().create(1, Some(Unknown)),
            Unproven,
        ),
        ("in flight", Rows::incarnated().create(1, None), Unproven),
        ("unreadable outcome", unreadable_outcome, Unproven),
        (
            "no-op",
            Rows::incarnated().create(1, Some(NoOp)),
            Unestablished,
        ),
        ("no start", Rows::incarnated(), Unestablished),
        (
            "a wake shows nothing",
            Rows::incarnated()
                .start(1, StartKindTag::Wake, NAME)
                .outcome(1, Effect),
            Unestablished,
        ),
        (
            "a create of another environment",
            Rows::incarnated()
                .start(1, StartKindTag::Create, "other")
                .outcome(1, Effect),
            Unestablished,
        ),
        // Rows of the same name at another provider.
        (
            "another provider's records",
            Rows::owned()
                .destroy(ProviderTag::Fly, NAME)
                .end(ProviderTag::Fly, NAME)
                .broken_destroy(None, Some(ProviderTag::Fly), Some(NAME))
                .broken_end(None, Some(ProviderTag::Fly), Some(NAME)),
            Owned,
        ),
        (
            "a row of no known thread",
            Rows::owned()
                .broken_incarnation(None)
                .broken_destroy(None, local, None),
            Owned,
        ),
    ];
    for (case, rows, expected) in cases {
        assert_eq!(rows.state(), expected, "{case}");
    }

    let mut elsewhere = Rows::owned().closed();
    elsewhere.ledger.incarnations = vec![incarnation(THREAD, 1, ProviderTag::Fly, NAME)];
    assert_eq!(elsewhere.state(), Ownership::OtherProvider);

    let only_broken = Rows::owned().broken_incarnation(Some("thread-9")).derive();
    assert_eq!(
        only_broken.quarantined_threads,
        BTreeSet::from([thread("thread-9")])
    );

    // Evidence that arrives later never undoes an earlier rule.
    for state in [
        destroyed,
        ended,
        unreadable,
        Quarantined,
        Closed,
        Superseded,
        Ownership::OtherProvider,
    ] {
        assert_eq!(state.with(Ownership::of_create(Some(Effect))), state);
    }
    for (state, outcome, expected) in [
        (Unestablished, Some(Effect), Owned),
        (Unestablished, Some(Unknown), Unproven),
        (Unproven, Some(Effect), Owned),
        (Unproven, Some(NoOp), Unproven),
        (Owned, Some(NoOp), Owned),
        (Owned, None, Owned),
    ] {
        assert_eq!(
            state.with(Ownership::of_create(outcome)),
            expected,
            "{state:?} {outcome:?}"
        );
    }
}

// S5, Q3
// Given: unreadable destroy, end and destroy outcome rows
// When: the table is derived
// Then: each is shown with the columns that can be read, and a destroy without a name halts
// automatic destroys for its thread, or for the install when it names no thread
#[test]
fn unreadable_rows_are_shown_and_halt_destroys_in_their_scope() {
    let mut rows = Rows::owned()
        .broken_destroy(Some("thread-4"), None, None)
        .broken_destroy(Some("thread-4"), None, None)
        .broken_destroy(None, None, None)
        .broken_end(Some("thread-5"), None, Some("env-5"));
    rows.records
        .destroy_outcomes
        .push(DestroyOutcomeRead::Unreadable { op_id: Some(12) });

    let shown = |table, thread: Option<&str>, name: Option<&str>, op_id| {
        Condition::UnreadableOwnershipRow {
            table,
            thread_id: thread.map(str::to_owned),
            provider: None,
            env_name: name.map(str::to_owned),
            op_id,
        }
    };
    assert_eq!(
        rows.derive().conditions,
        [
            shown("cloud_destroy_ops", Some("thread-4"), None, Some(11)),
            shown("cloud_destroy_ops", Some("thread-4"), None, Some(11)),
            shown("cloud_destroy_ops", None, None, Some(11)),
            shown("cloud_env_ends", Some("thread-5"), Some("env-5"), None),
            shown("cloud_destroy_outcomes", None, None, Some(12)),
            Condition::AutoDestroyHalted(AutoDestroyScope::Thread(thread("thread-4"))),
            Condition::AutoDestroyHalted(AutoDestroyScope::Install),
        ]
    );
}
