//! The GitHub binding rows: what one observation commits and what the readers answer.

use std::sync::{Arc, Mutex};

use storage::github_binding::{
    GithubBindingIdentity, GithubBindingRow, GithubExpect, GithubObserveOutcome, ObservedBinding,
    ObservedGithub,
};
use storage::{Database, MutationAdmission, Storage, StorageConfig, StorageHandle};

struct Fixture {
    storage: Storage,
    reader: Database,
    config: StorageConfig,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("github.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let reader = Database::open(&config).unwrap();
        Self {
            storage,
            reader,
            config,
            _dir: dir,
        }
    }

    fn handle(&self) -> StorageHandle {
        self.storage.handle()
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.db_path).unwrap()
    }

    fn commit(&self, observed: ObservedGithub) -> Committed {
        match self.handle().github_observe_commit(observed).unwrap() {
            GithubObserveOutcome::Committed {
                rows,
                quarantined,
                changed,
                diagnostics: _,
            } => Committed {
                rows,
                quarantined,
                changed,
            },
            GithubObserveOutcome::StateUnreadable => panic!("the counters are readable"),
        }
    }

    fn row(&self, key: &str) -> GithubBindingRow {
        self.reader.github_binding_row(key).unwrap().unwrap()
    }

    fn current(&self, expect: &GithubExpect) -> bool {
        self.reader.github_binding_current(expect).unwrap()
    }

    /// Writes around the table's constraints.
    fn damage(&self, sql: &str) {
        let connection = self.sql();
        connection
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        assert_eq!(connection.execute(sql, []).unwrap(), 1);
    }

    fn stored(&self) -> Vec<String> {
        let connection = self.sql();
        let mut statement = connection
            .prepare(
                "SELECT quote(binding_key)||quote(project_root)||quote(intake_thread)\
                 ||quote(generation)||quote(config_revision)||quote(config_fp)||quote(removed) \
                 FROM github_binding_state \
                 UNION ALL SELECT quote(last_generation)||quote(last_revision) \
                 FROM github_intake_state",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

struct Committed {
    rows: Vec<GithubBindingRow>,
    quarantined: Vec<Option<String>>,
    changed: bool,
}

fn bound(key: &str, thread: &str, config_fp: &str) -> ObservedBinding {
    ObservedBinding {
        binding_key: key.into(),
        identity: Some(GithubBindingIdentity {
            project_root: format!("/projects/{key}"),
            intake_thread: Some(thread.into()),
        }),
        config_fp: config_fp.into(),
        repos: None,
        lead: None,
    }
}

fn closed(key: &str) -> ObservedBinding {
    ObservedBinding {
        binding_key: key.into(),
        identity: None,
        config_fp: "closed".into(),
        repos: None,
        lead: None,
    }
}

fn seen(bindings: &[ObservedBinding]) -> ObservedGithub {
    ObservedGithub {
        enumerable: true,
        bindings: bindings.to_vec(),
    }
}

fn expect_of(row: &GithubBindingRow) -> GithubExpect {
    GithubExpect {
        binding_key: row.binding_key.clone(),
        generation: row.generation,
        config_revision: row.config_revision,
    }
}

// Given: no stored binding
// When: a usable and a never usable binding are observed, then observed again unchanged
// Then: the usable one gets a generation and a revision once and the other one no row
#[test]
fn first_observation_issues_generation_and_revision() {
    let f = Fixture::new();
    let observed = seen(&[bound("a", "T", "on"), closed("broken")]);

    let first = f.commit(observed.clone());

    assert!(first.changed);
    assert_eq!(
        first.rows,
        [GithubBindingRow {
            binding_key: "a".into(),
            project_root: "/projects/a".into(),
            intake_thread: Some("T".into()),
            generation: 1,
            config_revision: 1,
            config_fp: "on".into(),
            removed: false,
        }]
    );
    assert_eq!(f.row("a"), first.rows[0]);
    assert_eq!(f.reader.github_binding_row("broken").unwrap(), None);
    let stored = f.stored();
    let again = f.commit(observed);
    assert!(!again.changed);
    assert_eq!(again.rows, first.rows);
    assert_eq!(f.stored(), stored);
}

// Given: an observed binding
// When: it is turned off and on again
// Then: the revision moves both times and the generation stays
#[test]
fn off_then_on_moves_revision_twice_keeps_generation() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on")]));
    let first = f.row("a");

    f.commit(seen(&[bound("a", "T", "off")]));
    let off = f.row("a");
    f.commit(seen(&[bound("a", "T", "on")]));
    let on = f.row("a");

    assert_eq!(off.generation, first.generation);
    assert_eq!(on.generation, first.generation);
    assert!(first.config_revision < off.config_revision);
    assert!(off.config_revision < on.config_revision);
}

// Given: an observed binding
// When: its removal and the same binding added back are observed
// Then: the generation stays and no revision returns
#[test]
fn removal_then_same_readd_keeps_generation_and_never_reuses_a_revision() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on")]));
    let first = f.row("a");

    f.commit(seen(&[]));
    let removed = f.row("a");
    f.commit(seen(&[bound("a", "T", "on")]));
    let back = f.row("a");

    assert!(removed.removed);
    assert_eq!(removed.config_fp, "removed");
    assert_eq!(removed.intake_thread.as_deref(), Some("T"));
    assert!(!back.removed);
    assert_eq!(back.generation, first.generation);
    assert!(first.config_revision < removed.config_revision);
    assert!(removed.config_revision < back.config_revision);
}

// Given: work started under the first observed state of a binding
// When: its removal and the identical binding added back are observed
// Then: that expected state never matches again and the new one does
#[test]
fn expect_is_stale_after_observed_removal_and_readd() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on")]));
    let old = expect_of(&f.row("a"));
    assert!(f.current(&old));

    f.commit(seen(&[]));
    assert!(!f.current(&old));
    assert!(!f.current(&expect_of(&f.row("a"))), "a removed row");
    f.commit(seen(&[bound("a", "T", "on")]));

    assert!(!f.current(&old));
    assert!(f.current(&expect_of(&f.row("a"))));
    assert!(!f.current(&GithubExpect {
        binding_key: "absent".into(),
        ..old
    }));
}

// Given: two observed bindings
// When: one is removed while the other becomes unusable, and the removed one is added back
// Then: the removal is recorded and the expected state taken before it stays stale
#[test]
fn removal_beside_an_invalid_entry_is_recorded_and_old_expect_stays_stale() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on"), bound("b", "U", "on")]));
    let old = expect_of(&f.row("a"));

    f.commit(seen(&[closed("b")]));
    assert!(f.row("a").removed);
    f.commit(seen(&[bound("a", "T", "on"), closed("b")]));

    assert!(!f.current(&old));
    assert!(!f.row("a").removed);
    assert!(!f.row("b").removed);
}

// Given: an observed binding
// When: its thread and then its project root change
// Then: each is a new generation and a new revision
#[test]
fn identity_change_issues_new_generation() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on")]));
    let first = f.row("a");

    f.commit(seen(&[bound("a", "U", "on-u")]));
    let thread = f.row("a");
    let mut moved = bound("a", "U", "moved");
    moved.identity.as_mut().unwrap().project_root = "/elsewhere".into();
    f.commit(seen(&[moved]));
    let root = f.row("a");

    assert_eq!(thread.intake_thread.as_deref(), Some("U"));
    assert_eq!(root.project_root, "/elsewhere");
    assert!(first.generation < thread.generation);
    assert!(thread.generation < root.generation);
    assert!(first.config_revision < thread.config_revision);
    assert!(thread.config_revision < root.config_revision);
}

// Given: an observed binding
// When: it becomes unusable and then usable again with the same identity
// Then: the identity and generation are kept and the revision moves both times
#[test]
fn closed_binding_keeps_identity_moves_revision() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on")]));
    let first = f.row("a");

    f.commit(seen(&[closed("a")]));
    let unusable = f.row("a");
    f.commit(seen(&[bound("a", "T", "on")]));
    let back = f.row("a");

    assert_eq!(unusable.config_fp, "closed");
    assert_eq!(unusable.project_root, first.project_root);
    assert_eq!(unusable.intake_thread, first.intake_thread);
    assert_eq!(unusable.generation, first.generation);
    assert!(!unusable.removed);
    assert_eq!(back.generation, first.generation);
    assert!(first.config_revision < unusable.config_revision);
    assert!(unusable.config_revision < back.config_revision);
}

// Given: two observed bindings
// When: an observation cannot list the binding names
// Then: no row and no counter changes
#[test]
fn unenumerable_bindings_remove_nothing() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on"), bound("b", "U", "on")]));
    let stored = f.stored();

    let outcome = f.commit(ObservedGithub {
        enumerable: false,
        bindings: Vec::new(),
    });

    assert!(!outcome.changed);
    assert_eq!(f.stored(), stored);
}

// Given: two observed bindings, one row of which was damaged
// When: the file is observed again
// Then: the damaged row is deleted, reported and reissued with new values; the other stays
#[test]
fn damaged_row_quarantined_and_readded_with_new_values_others_unchanged() {
    let f = Fixture::new();
    let observed = seen(&[bound("a", "T", "on"), bound("b", "U", "on")]);
    f.commit(observed.clone());
    let (a, b) = (f.row("a"), f.row("b"));
    f.damage("UPDATE github_binding_state SET generation = 0 WHERE binding_key = 'a'");
    assert!(f.reader.github_binding_row("a").is_err());
    assert!(!f.current(&expect_of(&a)));

    let outcome = f.commit(observed);

    assert_eq!(outcome.quarantined, [Some("a".to_owned())]);
    assert!(outcome.changed);
    let reissued = f.row("a");
    assert!(reissued.generation > a.generation.max(b.generation));
    assert!(reissued.config_revision > a.config_revision.max(b.config_revision));
    assert_eq!(f.row("b"), b);
}

// Given: an observed binding and a counter that does not decode
// When: a change is observed
// Then: nothing is written and the outcome says why
#[test]
fn damaged_counter_row_commits_nothing() {
    for damage in [
        "UPDATE github_intake_state SET last_generation = -1",
        "UPDATE github_intake_state SET last_revision = 'many'",
        "DELETE FROM github_intake_state",
    ] {
        let f = Fixture::new();
        f.commit(seen(&[bound("a", "T", "on")]));
        f.damage(damage);
        f.damage("UPDATE github_binding_state SET removed = 2");
        let stored = f.stored();

        let outcome = f
            .handle()
            .github_observe_commit(seen(&[bound("b", "U", "on")]))
            .unwrap();

        assert_eq!(outcome, GithubObserveOutcome::StateUnreadable, "{damage}");
        assert_eq!(f.stored(), stored, "{damage}");
    }
}

// Given: a binding whose row is damaged and then left out of the file
// When: it is observed again later
// Then: it gets values above every one issued before
#[test]
fn counters_never_reissued_across_quarantine() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on")]));
    let first = f.row("a");
    f.damage("UPDATE github_binding_state SET config_revision = 0");

    let gone = f.commit(seen(&[]));
    assert_eq!(gone.quarantined, [Some("a".to_owned())]);
    assert!(gone.rows.is_empty());
    f.commit(seen(&[bound("a", "T", "on")]));

    let back = f.row("a");
    assert!(back.generation > first.generation);
    assert!(back.config_revision > first.config_revision);
}

// Given: a bound thread
// When: the removal of its binding is observed
// Then: the thread is no longer bound
#[test]
fn thread_bound_ignores_removed_rows() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on")]));
    assert!(f.reader.github_thread_bound("T").unwrap());

    f.commit(seen(&[]));

    assert!(!f.reader.github_thread_bound("T").unwrap());
}

// Given: two bound threads, one of which has a damaged row
// When: each thread is asked about
// Then: only the damaged row's thread fails
#[test]
fn thread_bound_fails_only_for_the_damaged_rows_thread() {
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on"), bound("b", "U", "on")]));
    f.damage("UPDATE github_binding_state SET removed = 2 WHERE binding_key = 'a'");

    assert!(f.reader.github_thread_bound("T").is_err());
    assert!(f.reader.github_thread_bound("U").unwrap());
    assert!(!f.reader.github_thread_bound("V").unwrap());
}

// Given: a writer with a request admission and a write that fails after the first row
// When: an observation is committed
// Then: it fails, no admission is taken or kept and nothing of it remains
#[test]
fn failed_observe_commit_takes_no_admission_and_rolls_back() {
    struct Probe(Arc<Mutex<u32>>);
    impl MutationAdmission for Probe {
        fn persistence_failed(&mut self) {
            *self.0.lock().unwrap() += 1;
        }
    }
    let f = Fixture::new();
    f.commit(seen(&[bound("a", "T", "on")]));
    let admitted: Arc<Mutex<u32>> = Arc::default();
    let failures: Arc<Mutex<u32>> = Arc::default();
    let (count, failed) = (admitted.clone(), failures.clone());
    let handle = f.handle();
    assert!(handle.install_request_admission(Arc::new(move |_| {
        *count.lock().unwrap() += 1;
        Box::new(Probe(failed.clone()))
    })));
    f.sql()
        .execute_batch(
            "CREATE TRIGGER refuse_c BEFORE INSERT ON github_binding_state \
             WHEN NEW.binding_key = 'c' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    let stored = f.stored();

    let error = handle
        .github_observe_commit(seen(&[
            bound("a", "T", "off"),
            bound("b", "U", "on"),
            bound("c", "V", "on"),
        ]))
        .unwrap_err();

    assert!(error.to_string().contains("injected"), "{error}");
    assert_eq!(f.stored(), stored);
    assert_eq!(*admitted.lock().unwrap(), 0);
    assert_eq!(*failures.lock().unwrap(), 0);
}
