use std::collections::{BTreeMap, BTreeSet};

use cloud::{EnvState, EnvironmentId, EnvironmentInfo, EnvironmentName, MachineCheck};
use config::CloudProviderKind;
use storage::cloud_ledger::LedgerNames;

use crate::cap::{Attribution, EnvKey, Event, EvidenceToken, ProjectKey, RunKey, ThreadKey};
use crate::control::EnvClass;
use crate::control::observe::{
    AbsentEnvironment, Classes, ListContext, ListPlan, class_of, plan_list,
};
use crate::control::ownership::{LaneEnvironment, Ownership, OwnershipTable};

const SEQ: u64 = 5;

fn env(name: &str) -> EnvKey {
    EnvKey {
        provider: CloudProviderKind::Local,
        name: EnvironmentName::new(name).unwrap(),
    }
}

fn key(name: &str) -> RunKey {
    RunKey::Env(env(name))
}

fn opaque(id: &str) -> RunKey {
    RunKey::Opaque(EvidenceToken(id.into()))
}

fn listed(id: &str, state: EnvState) -> EnvironmentInfo {
    EnvironmentInfo {
        id: EnvironmentId::new(id),
        state,
        machine: MachineCheck::NotReported,
    }
}

fn running(key: RunKey, project: Option<&str>) -> Event {
    Event::Running {
        key,
        attribution: project.map_or(Attribution::Uncertain, |project| {
            Attribution::Project(ProjectKey(project.into()))
        }),
    }
}

fn not_running(key: RunKey) -> Event {
    Event::NotRunning { key }
}

fn absent(lane: &str) -> AbsentEnvironment {
    AbsentEnvironment {
        thread: ThreadKey(lane.into()),
        incarnation: 1,
        env: env(&format!("env-{lane}")),
    }
}

// S6
// Given: environments that are busy, changed since the list was sent, changed before it,
// asleep, listed or missing, and ones the ledger does not know
// When: one list is read
// Then: only what nothing touched is judged, only a missing owned environment ends, and no
// start is resolved
#[test]
fn a_list_applies_only_where_nothing_changed() {
    let incarnations = [
        ("gone", Ownership::Owned),
        ("busy", Ownership::Owned),
        ("raced", Ownership::Owned),
        ("older", Ownership::Owned),
        ("asleep", Ownership::Owned),
        ("busylisted", Ownership::Owned),
        ("unproven", Ownership::Unproven),
        ("unprovengone", Ownership::Unproven),
    ];
    let owned = OwnershipTable {
        incarnations: incarnations
            .into_iter()
            .map(|(lane, state)| {
                let entry = LaneEnvironment {
                    env: env(&format!("env-{lane}")),
                    project: Some(ProjectKey(format!("project-{lane}"))),
                    state,
                    created: state,
                };
                ((ThreadKey(lane.into()), 1), entry)
            })
            .collect(),
        ..OwnershipTable::default()
    };
    let names = LedgerNames {
        named: BTreeSet::from([("local".into(), "env-named".into())]),
        unnamed: Vec::new(),
    };
    let busy = BTreeSet::from([env("env-busy"), env("env-busylisted")]);
    let changed = BTreeMap::from([(env("env-raced"), SEQ), (env("env-older"), SEQ - 1)]);
    let counted: BTreeMap<RunKey, Attribution> = [
        key("env-gone"),
        key("env-busy"),
        key("env-raced"),
        key("env-unprovengone"),
        key("env-stray"),
        opaque("Gone_ID"),
    ]
    .map(|key| (key, Attribution::Uncertain))
    .into();
    let context = ListContext {
        provider: CloudProviderKind::Local,
        seq: SEQ,
        changed: &changed,
        busy: &busy,
        running: &counted,
        owned: &owned,
        names: &names,
    };

    let plan = plan_list(
        &context,
        &[
            listed("env-asleep", EnvState::Asleep),
            listed("env-busylisted", EnvState::Awake),
            listed("env-unproven", EnvState::Transitioning),
            listed("env-named", EnvState::Failed),
            listed("env-foreign", EnvState::Unknown),
            listed("Bad_ID", EnvState::Awake),
        ],
    );

    assert_eq!(
        plan,
        ListPlan {
            ended: vec![absent("gone"), absent("older")],
            events: vec![
                not_running(key("env-asleep")),
                running(key("env-unproven"), Some("project-unproven")),
                running(key("env-named"), None),
                running(key("env-foreign"), None),
                running(opaque("Bad_ID"), None),
                not_running(key("env-gone")),
                not_running(key("env-older")),
                not_running(key("env-stray")),
                not_running(key("env-unprovengone")),
                not_running(opaque("Gone_ID")),
            ],
            unattributed: vec![key("env-foreign"), opaque("Bad_ID")],
            observed: vec![
                (env("env-asleep"), EnvState::Asleep),
                (env("env-unproven"), EnvState::Transitioning),
                (env("env-named"), EnvState::Failed),
                (env("env-foreign"), EnvState::Unknown),
            ],
        }
    );
}

// T35, D-3c-8
// Given: names that an incarnation, a destroy of an orphan, another row, this install or
// nobody has
// When: each is classed
// Then: the first rule that applies gives the class
#[test]
fn the_first_rule_that_applies_classes_an_environment() {
    let thread = ThreadKey("made".into());
    let made = env("env-made");
    let lanes = BTreeMap::from([(&made, (&thread, 2))]);
    let disposed = BTreeSet::from([env("env-made"), env("env-disposed")]);
    let named = |name: &str| ("local".to_owned(), name.to_owned());
    let names = LedgerNames {
        named: ["env-made", "env-disposed", "env-row"].map(named).into(),
        unnamed: Vec::new(),
    };
    let mut classes = Classes {
        lanes: &lanes,
        disposed: &disposed,
        names: &names,
        ambiguous: false,
    };
    let lane = EnvClass::Lane {
        thread: thread.clone(),
        incarnation: 2,
    };

    for ours in [true, false] {
        assert_eq!(class_of(&classes, &made, ours), lane);
        let class = class_of(&classes, &env("env-disposed"), ours);
        assert_eq!(class, EnvClass::Disposed);
        assert_eq!(class_of(&classes, &env("env-row"), ours), EnvClass::RowOnly);
    }
    for ambiguous in [false, true] {
        classes.ambiguous = ambiguous;
        let class = class_of(&classes, &env("env-stray"), true);
        assert_eq!(class, EnvClass::Orphan { ambiguous });
        let class = class_of(&classes, &env("env-stray"), false);
        assert_eq!(class, EnvClass::Foreign);
    }
}

// D-3c-4
// Given: two closed lanes whose environments are missing, only one of them known to have been
// created
// When: a list is read
// Then: only that one ends
#[test]
fn a_closed_lane_ends_only_what_it_created() {
    let owned = OwnershipTable {
        incarnations: [("made", Ownership::Owned), ("maybe", Ownership::Unproven)]
            .into_iter()
            .map(|(lane, created)| {
                let entry = LaneEnvironment {
                    env: env(&format!("env-{lane}")),
                    project: None,
                    state: Ownership::Closed,
                    created,
                };
                ((ThreadKey(lane.into()), 1), entry)
            })
            .collect(),
        ..OwnershipTable::default()
    };
    let (changed, busy, running) = (BTreeMap::new(), BTreeSet::new(), BTreeMap::new());
    let names = LedgerNames::default();
    let context = ListContext {
        provider: CloudProviderKind::Local,
        seq: SEQ,
        changed: &changed,
        busy: &busy,
        running: &running,
        owned: &owned,
        names: &names,
    };

    assert_eq!(plan_list(&context, &[]).ended, [absent("made")]);
}
