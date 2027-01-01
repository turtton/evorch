//! The installed GitHub host over a real runtime, storage and command host: what an
//! observation commits, when an intake is current, which threads are eligible and how the
//! chat starts one.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::channel;

use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventKind, EventReceiver};
use runtime::github_intake::{GithubClaim, GithubIntakeAuthority, INTAKE_CATEGORY};
use runtime::{IntakeKind, RunId};
use storage::github_binding::{GithubBindingRow, GithubExpect};
use workspace_state::{LaneLink, LanePolicy, SidebarDocument, SidebarStore};

use super::authority::{self, CurrentGithub, GithubAuthority, Select};
use super::host::GithubHost;
use super::ingress_tests::{Harness, T, discord, run_of};
use super::observe::ObserveError;
use crate::commands::{
    ChatInput, ComposerRole, ContinueInput, HostCommand, HostEvent, RejectKind, StopExpectation,
};

const OTHER: &str = "thread-other";

/// A core whose installed host has observed one enabled binding naming an eligible thread.
fn intake_core() -> (Harness, Arc<GithubHost>) {
    let core = Harness::new();
    core.intake_thread(T);
    core.write_config(&core.enabled_github(T));
    let host = core.install();
    (core, host)
}

/// A second binding, of another project root.
fn second(root: &str) -> String {
    format!(
        "[github.bindings.other]\nenabled = true\nproject_root = \"{root}\"\nintake_thread = \"{OTHER}\"\nrepos = [\"octo/other\"]\n"
    )
}

fn current(host: &GithubHost, thread: &str) -> Option<CurrentGithub> {
    authority::current(&host.parts, Select::Thread(thread))
}

/// What the runtime would be told about an intake of this shape.
fn is_current(core: &Harness, host: &GithubHost, thread: &str, generation: u64) -> bool {
    GithubAuthority(host.parts.clone()).is_current(GithubClaim {
        project_root: &core.project(),
        thread,
        generation: config::GithubGeneration::from_u64(generation),
    })
}

fn row(core: &Harness, key: &str) -> GithubBindingRow {
    core.runtime
        .with_storage_reader(|db| db.github_binding_row(key))
        .unwrap()
        .unwrap()
        .unwrap()
}

fn expect_current(core: &Harness, row: &GithubBindingRow) -> bool {
    let expect = GithubExpect {
        binding_key: row.binding_key.clone(),
        generation: row.generation,
        config_revision: row.config_revision,
    };
    core.runtime
        .with_storage_reader(|db| db.github_binding_current(&expect))
        .unwrap()
        .unwrap()
}

/// Every stored binding value and both counters.
fn stored(core: &Harness) -> Vec<String> {
    let database = core.database();
    let mut statement = database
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

fn damage(core: &Harness, sql: &str) {
    let database = core.database();
    database
        .pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    assert!(database.execute(sql, []).unwrap() > 0);
}

fn edit_sidebar(core: &Harness, edit: impl FnOnce(&mut SidebarDocument)) {
    let store = SidebarStore::new(core.config_dir().join("sidebar.json"));
    let lock = store.lock().unwrap();
    let mut document = store.read_unlocked().unwrap();
    edit(&mut document);
    store.write(&lock, &document).unwrap();
}

/// Makes the sidebar list `run` in the intake thread's history.
fn list_run(core: &Harness, run: &str) {
    edit_sidebar(core, |document| {
        let record = document
            .sidebar
            .threads
            .iter_mut()
            .find(|record| record.id.to_string() == T)
            .unwrap();
        if !record.run_ids.iter().any(|listed| listed == run) {
            record.run_ids.push(run.into());
        }
        record.root_run_id = Some(run.into());
    });
}

fn record_start(core: &Harness, run: &str, generation: Option<&str>) {
    core.database()
        .execute(
            "INSERT INTO thread_root_starts(run_id, thread_id, intake_generation, created_at_ns) VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![run, T, generation],
        )
        .unwrap();
}

fn descriptor(core: &Harness, run: RunId) -> serde_json::Value {
    let record = core
        .runtime
        .with_storage_reader(|db| db.run_context(&run.to_string()))
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(&record.config_json).unwrap()
}

/// Starts the intake by a first message, sees its turn through and stops it.
async fn finished_intake(core: &mut Harness) -> RunId {
    let run = run_of(&core.send_text(T, "s1").unwrap());
    core.waiting(run).await;
    core.host
        .service_mut()
        .submit_authorized(HostCommand::StopChat {
            thread_id: T.into(),
            expected_root: run.to_string(),
            expected: StopExpectation::RootOnly,
        });
    core.runtime.wait(run).await.unwrap();
    run
}

/// The diagnostics with `code` published so far.
async fn published(core: &Harness, events: &mut EventReceiver, code: &str) -> Vec<String> {
    core.runtime.event_bus().emit(Event::new(DiagnosticEvent {
        source: "test".into(),
        severity: DiagnosticSeverity::Warning,
        code: "marker".into(),
        detail: String::new(),
        run_id: None,
        thread_id: None,
        call_id: None,
    }));
    let mut found = Vec::new();
    loop {
        if let EventKind::Diagnostic(event) = events.recv().await.unwrap().kind {
            if event.code == "marker" {
                return found;
            }
            if event.code == code {
                assert_eq!(event.source, "github_intake");
                found.push(event.detail);
            }
        }
    }
}

// Given: a stored binding
// When: the main file cannot be observed
// Then: nothing is committed and the rows stay
#[tokio::test]
async fn unobservable_commits_nothing_and_rows_stay() {
    let (core, host) = intake_core();
    let before = stored(&core);
    let unobservable = |core: &Harness| {
        assert!(matches!(host.observe(), Err(ObserveError::Unobservable(_))));
        assert_eq!(stored(core), before);
    };
    std::fs::remove_file(core.main_file()).unwrap();
    unobservable(&core);
    std::fs::create_dir(core.main_file()).unwrap();
    unobservable(&core);
    std::fs::remove_dir(core.main_file()).unwrap();
    for text in ["[github", "version = 3\ngithub = 1\n"] {
        core.write_config(text);
        unobservable(&core);
    }
}

// Given: an observation paused between its read and its commit
// When: the file changes and a second observation starts
// Then: the second waits for the lock, so the newer file is committed last
#[tokio::test]
async fn observations_commit_in_read_order() {
    let (core, host) = intake_core();
    core.write_config(
        &core
            .enabled_github(T)
            .replace("repos", "poll_interval_minutes = 7\nrepos"),
    );
    let (has_read, first_has_read) = channel();
    let (release, released) = channel::<()>();
    *host.hooks.after_read.lock().unwrap() = Some(Box::new(move || {
        has_read.send(()).unwrap();
        released.recv().unwrap();
    }));
    let first = {
        let host = host.clone();
        std::thread::spawn(move || host.observe().unwrap().rows)
    };
    first_has_read.recv().unwrap();
    core.write_config(
        &core
            .enabled_github(T)
            .replace("enabled = true", "enabled = false"),
    );
    let (at_lock, second_at_lock) = channel();
    let probe = host.clone();
    *host.hooks.before_lock.lock().unwrap() = Some(Box::new(move || {
        assert!(
            probe.observe_lock.try_lock().is_err(),
            "the first observation holds the lock from its read to its commit"
        );
        at_lock.send(()).unwrap();
    }));
    let second = {
        let host = host.clone();
        std::thread::spawn(move || host.observe().unwrap().rows)
    };
    second_at_lock.recv().unwrap();
    release.send(()).unwrap();
    let first = first.join().unwrap();
    let second = second.join().unwrap();

    assert!(first[0].config_revision < second[0].config_revision);
    assert_ne!(first[0].config_fp, second[0].config_fp);
    assert_eq!(row(&core, "app"), second[0]);
}

// Given: a changed identity whose commit fails
// When: it is observed and then asked about
// Then: the observation fails, the rows stay and the new identity is not current
#[tokio::test]
async fn commit_failure_returns_err_and_keeps_rows() {
    let (core, host) = intake_core();
    core.intake_thread(OTHER);
    let generation = row(&core, "app").generation;
    core.database()
        .execute_batch(
            "CREATE TRIGGER refuse_update BEFORE UPDATE ON github_binding_state \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    let before = stored(&core);
    core.write_config(&core.enabled_github(OTHER));

    assert!(matches!(host.observe(), Err(ObserveError::Storage(_))));

    assert_eq!(stored(&core), before);
    assert_eq!(current(&host, OTHER), None);
    assert!(!is_current(&core, &host, OTHER, generation));
}

// Given: an observed binding
// When: the owner saves the settings without it
// Then: the save itself commits the removal
#[tokio::test]
async fn save_commits_observed_removal() {
    let (core, _host) = intake_core();
    let before = row(&core, "app");

    core.save("version = 3\n");

    let after = row(&core, "app");
    assert!(after.removed);
    assert!(after.config_revision > before.config_revision);
}

// Given: two bindings
// When: one is removed while the other's intake thread becomes unreadable, then it returns
// Then: the removal is recorded and the state taken before it stays stale
#[tokio::test]
async fn removal_beside_invalid_intake_thread_is_observed() {
    let (core, host) = intake_core();
    let both = format!("{}{}", core.enabled_github(T), second("/work/other"));
    core.write_config(&both);
    host.observe().unwrap();
    let old = row(&core, "app");
    assert!(expect_current(&core, &old));

    core.write_config(&format!(
        "version = 3\n{}",
        second("/work/other").replace(&format!("\"{OTHER}\""), "7")
    ));
    let observation = host.observe().unwrap();
    assert!(!observation.settings.designation_complete);
    assert!(observation.settings.bindings_enumerable);
    assert!(row(&core, "app").removed);
    core.write_config(&both);
    host.observe().unwrap();

    assert!(!expect_current(&core, &old));
    assert!(expect_current(&core, &row(&core, "app")));
}

// Given: stored bindings
// When: `bindings` is present but not a table
// Then: nothing is removed and no row changes
#[tokio::test]
async fn non_table_bindings_keep_rows() {
    let (core, host) = intake_core();
    let before = stored(&core);
    core.write_config("version = 3\n[github]\nbindings = 5\n");

    host.observe().unwrap();

    assert_eq!(stored(&core), before);
}

// Given: two damaged rows
// When: the file is observed
// Then: each is reported once by a diagnostic and the observation succeeds
#[tokio::test]
async fn quarantine_emits_one_diagnostic_per_row() {
    let (core, host) = intake_core();
    core.write_config(&format!(
        "{}{}",
        core.enabled_github(T),
        second("/work/other")
    ));
    host.observe().unwrap();
    damage(&core, "UPDATE github_binding_state SET generation = 0");
    let mut events = core.runtime.event_bus().subscribe();

    assert_eq!(host.observe().unwrap().rows.len(), 2);

    let mut reported = published(&core, &mut events, "github_binding_row_quarantined").await;
    reported.sort();
    assert_eq!(reported, ["app", "other"]);
}

// Given: counters that do not decode
// When: the file is observed twice
// Then: nothing is committed and the host says so once
#[tokio::test]
async fn unreadable_counters_are_reported_once() {
    let (core, host) = intake_core();
    damage(&core, "UPDATE github_intake_state SET last_revision = -1");
    let before = stored(&core);
    let mut events = core.runtime.event_bus().subscribe();

    for _ in 0..2 {
        assert!(matches!(host.observe(), Err(ObserveError::StateUnreadable)));
    }

    assert_eq!(stored(&core), before);
    let reported = published(&core, &mut events, "github_intake_state_unreadable").await;
    assert_eq!(reported.len(), 1);
}

// Given: a binding with an empty name beside a usable one
// When: the file is observed
// Then: the usable one is stored
#[tokio::test]
async fn an_empty_binding_name_does_not_stop_the_others() {
    let (core, host) = intake_core();
    core.write_config(&format!(
        "{}{}",
        core.enabled_github(T),
        second("/work/other").replace("bindings.other", "bindings.\"\"")
    ));

    let observation = host.observe().unwrap();

    assert_eq!(observation.settings.bindings.len(), 2);
    assert_eq!(observation.rows.len(), 1);
}

// Given: a current intake
// When: the file cannot be observed or its settings cannot be loaded
// Then: it is not current and the rows are untouched
#[tokio::test]
async fn unobservable_or_unloadable_config_never_current() {
    let (core, host) = intake_core();
    let generation = row(&core, "app").generation;
    assert!(is_current(&core, &host, T, generation));
    let before = stored(&core);
    let gone = |core: &Harness| {
        assert_eq!(current(&host, T), None);
        assert!(!is_current(core, &host, T, generation));
        assert_eq!(stored(core), before);
    };
    std::fs::remove_file(core.main_file()).unwrap();
    gone(&core);
    std::fs::create_dir(core.main_file()).unwrap();
    gone(&core);
    std::fs::remove_dir(core.main_file()).unwrap();
    for text in [
        "[github".to_owned(),
        "version = 3\ngithub = 1\n".to_owned(),
        format!("{}[discord]\nbindings = 1\n", core.enabled_github(T)),
    ] {
        core.write_config(&text);
        gone(&core);
    }
}

// Given: a current intake
// When: the file removes, disables or closes it and nothing observes that
// Then: it is not current at once
#[tokio::test]
async fn removed_disabled_or_closed_not_current_without_observation() {
    let (core, host) = intake_core();
    let before = stored(&core);
    for text in [
        "version = 3\n".to_owned(),
        core.enabled_github(T)
            .replace("enabled = true", "enabled = false"),
        format!("{}surprise = 1\n", core.enabled_github(T)),
    ] {
        core.write_config(&text);
        assert_eq!(current(&host, T), None, "{text}");
        assert_eq!(stored(&core), before);
    }
}

// Given: a current intake
// When: a claim of another generation, thread or root asks
// Then: only the exact claim is current
#[tokio::test]
async fn generation_mismatch_not_current() {
    let (core, host) = intake_core();
    let generation = row(&core, "app").generation;

    assert!(is_current(&core, &host, T, generation));
    assert!(!is_current(&core, &host, T, generation + 1));
    assert!(!is_current(&core, &host, OTHER, generation));
    assert!(
        !GithubAuthority(host.parts.clone()).is_current(GithubClaim {
            project_root: &core.config_dir(),
            thread: T,
            generation: config::GithubGeneration::from_u64(generation),
        })
    );
}

// Given: a current intake
// When: the file names another thread, or adds a removed binding back
// Then: it is current only once that was observed
#[tokio::test]
async fn unobserved_identity_change_or_readd_not_current_until_observed() {
    let (core, host) = intake_core();
    core.intake_thread(OTHER);
    let first = current(&host, T).unwrap().generation;

    core.write_config(&core.enabled_github(OTHER));
    assert_eq!(current(&host, OTHER), None);
    host.observe().unwrap();
    let moved = current(&host, OTHER).unwrap().generation;
    assert!(moved > first);

    core.write_config("version = 3\n");
    host.observe().unwrap();
    core.write_config(&core.enabled_github(OTHER));
    assert_eq!(current(&host, OTHER), None);
    host.observe().unwrap();
    assert_eq!(current(&host, OTHER).unwrap().generation, moved);
}

// Given: two bindings that reach one project root by different spellings
// When: either is asked about
// Then: neither is current
#[cfg(unix)]
#[tokio::test]
async fn two_bindings_same_canonical_root_not_current() {
    let (core, host) = intake_core();
    core.intake_thread(OTHER);
    let alias = core.config_dir().join("alias");
    std::os::unix::fs::symlink(core.project(), &alias).unwrap();
    core.write_config(&format!(
        "{}{}",
        core.enabled_github(T),
        second(&alias.display().to_string())
    ));
    assert_eq!(host.observe().unwrap().settings.bindings.len(), 2);

    assert_eq!(current(&host, T), None);
    assert_eq!(current(&host, OTHER), None);

    core.write_config(&core.enabled_github(T));
    assert!(current(&host, T).is_some());
}

// Given: an observation lock that is held
// When: the authority is asked
// Then: it answers without the lock
#[tokio::test]
async fn authority_answers_while_observe_lock_held() {
    let (core, host) = intake_core();
    let generation = row(&core, "app").generation;

    let _observing = host.observe_lock.lock().unwrap();

    assert!(is_current(&core, &host, T, generation));
}

// Given: a finished GitHub intake whose start record is gone, so only its saved descriptor
//        says what it was
// When: the owner resumes it
// Then: the lower reader judges it, also under the registration's locks, and it registers
#[tokio::test(flavor = "multi_thread")]
async fn resume_with_history_judged_by_lower_reader_registers() {
    let (mut core, host) = intake_core();
    let run = finished_intake(&mut core).await;
    core.database()
        .execute("DELETE FROM thread_root_starts", [])
        .unwrap();
    list_run(&core, &run.to_string());
    assert!(current(&host, T).is_some());

    let events = core
        .host
        .service_mut()
        .submit_authorized(HostCommand::ContinueChat(ContinueInput {
            project_root: None,
            thread_id: T.into(),
            composer_role: ComposerRole::Orchestrator,
            automatic: false,
        }));

    let [HostEvent::ChatAccepted { run_id, .. }] = events.as_slice() else {
        panic!("accepted: {events:?}")
    };
    assert_eq!(run_id, &run.to_string());
    core.waiting(run).await;
}

// Given: a thread with a run no start record and no saved intake marker names
// When: eligibility is judged
// Then: it counts as ordinary work
#[tokio::test]
async fn legacy_ordinary_thread_without_start_record_not_eligible() {
    let (core, host) = intake_core();
    assert!(current(&host, T).is_some(), "an empty history is eligible");

    list_run(&core, "run-1");

    assert_eq!(current(&host, T), None);
}

// Given: a thread whose history is a GitHub intake
// When: its saved descriptor, or the start records, cannot be read
// Then: it is not eligible
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_saved_history_not_eligible() {
    let (mut core, host) = intake_core();
    let run = finished_intake(&mut core).await;
    list_run(&core, &run.to_string());
    assert!(current(&host, T).is_some());

    core.database()
        .execute_batch("ALTER TABLE thread_root_starts RENAME TO unreadable_starts")
        .unwrap();
    assert_eq!(current(&host, T), None);

    core.database()
        .execute_batch(
            "ALTER TABLE unreadable_starts RENAME TO thread_root_starts; \
             DELETE FROM thread_root_starts;",
        )
        .unwrap();
    assert!(current(&host, T).is_some(), "the descriptor still says it");
    damage(&core, "UPDATE run_contexts SET config_json = '{'");
    assert_eq!(current(&host, T), None);
}

// Given: a thread a Discord intake was started in
// When: eligibility is judged
// Then: it is not eligible
#[tokio::test]
async fn discord_started_run_not_eligible() {
    let (core, host) = intake_core();

    record_start(&core, "run-1", Some("i0000000000000001-1"));

    assert_eq!(current(&host, T), None);
}

// Given: a thread with a GitHub intake start
// When: a Discord start joins it
// Then: it stops being eligible
#[tokio::test]
async fn mixed_github_and_discord_history_not_eligible() {
    let (core, host) = intake_core();
    record_start(&core, "run-1", Some("github:1"));
    assert!(current(&host, T).is_some());

    record_start(&core, "run-2", Some("i0000000000000001-1"));

    assert_eq!(current(&host, T), None);
}

// Given: an eligible thread
// When: the sidebar moves it to another project
// Then: it is not eligible
#[tokio::test]
async fn thread_of_another_project_not_eligible() {
    let (core, host) = intake_core();
    assert!(current(&host, T).is_some());
    let elsewhere = core.config_dir().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();

    edit_sidebar(&core, |document| {
        let other = workspace_state::ProjectId::new("p2");
        document
            .sidebar
            .add_project(other.clone(), "elsewhere", &elsewhere)
            .unwrap();
        document.sidebar.threads[0].project_id = other;
    });

    assert_eq!(current(&host, T), None);
}

// Given: an eligible thread
// When: it is a lane's thread
// Then: it is not eligible
#[tokio::test]
async fn lane_thread_not_eligible() {
    let (core, host) = intake_core();
    assert!(current(&host, T).is_some());

    edit_sidebar(&core, |document| {
        document.sidebar.threads[0].lane = Some(LaneLink {
            lane_id: "lane-1".into(),
            origin_thread_id: workspace_state::ThreadId::new("thread-origin"),
            lead_thread_id: None,
            policy: LanePolicy::Detached,
            management_revision: 1,
            detached_since_management_revision: Some(1),
            close_archive: None,
        });
    });

    assert_eq!(current(&host, T), None);
}

// Given: a finished GitHub intake
// When: the owner sends another message
// Then: the same intake conversation continues
#[tokio::test(flavor = "multi_thread")]
async fn second_send_to_finished_github_intake_continues_it() {
    let (mut core, _host) = intake_core();
    let run = finished_intake(&mut core).await;

    let next = run_of(&core.send_text(T, "s2").unwrap());
    core.waiting(next).await;

    assert_eq!(next, run);
    assert_eq!(
        core.runtime.saved_intake_kind(&next.to_string()),
        Some(IntakeKind::Github)
    );
    assert_eq!(core.requests.load(Ordering::SeqCst), 2);
}

// Given: a Discord binding in an include, off, naming another thread
// When: it names the GitHub intake thread instead
// Then: the GitHub binding is not current
#[tokio::test]
async fn disabled_discord_binding_in_include_naming_intake_thread_blocks() {
    let (core, host) = intake_core();
    core.write_config(&format!(
        "include = [\"discord.toml\"]\n{}",
        core.enabled_github(T)
    ));
    let include = core.config_dir().join("discord.toml");
    std::fs::write(&include, discord("thread-discord", &core.project(), false)).unwrap();
    assert!(current(&host, T).is_some());

    std::fs::write(&include, discord(T, &core.project(), false)).unwrap();

    assert_eq!(current(&host, T), None);
}

// Given: a GitHub binding with a conversation thread
// When: a Discord binding takes that thread as its intake
// Then: the GitHub binding is not current
#[tokio::test]
async fn discord_binding_naming_conversation_thread_blocks() {
    let (core, host) = intake_core();
    let github = format!(
        "{}conversation_thread = \"thread-lead\"\n",
        core.enabled_github(T)
    );
    core.write_config(&github);
    host.observe().unwrap();
    assert!(current(&host, T).is_some());

    core.write_config(&format!(
        "{github}{}",
        discord("thread-lead", &core.project(), true)
    ));

    assert_eq!(current(&host, T), None);
}

// Given: a Discord binding in the Phase 1 form
// When: it names the GitHub intake thread
// Then: the GitHub binding is not current
#[tokio::test]
async fn phase_one_discord_binding_naming_thread_blocks() {
    let (core, host) = intake_core();
    let phase_one = |thread: &str| {
        format!(
            "{}[discord.bindings.old]\nenabled = false\nproject_root = \"/work/old\"\nguild_id = \"100\"\nchannel_id = \"250\"\nbot_user_id = \"300\"\nintake_thread = \"{thread}\"\ncredential = {{ type = \"keyring\", service = \"evorch\", account = \"discord-old\" }}\ncontent_disclosure_confirmed = true\n",
            core.enabled_github(T)
        )
    };
    core.write_config(&phase_one("thread-old"));
    assert!(current(&host, T).is_some());

    core.write_config(&phase_one(T));

    assert_eq!(current(&host, T), None);
}

// Given: a current intake
// When: the Discord settings cannot be composed
// Then: no GitHub binding is current
#[tokio::test]
async fn uncomposable_discord_settings_block_every_github_binding() {
    let (core, host) = intake_core();
    core.intake_thread(OTHER);
    let elsewhere = core.config_dir().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    edit_sidebar(&core, |document| {
        let other = workspace_state::ProjectId::new("p2");
        document
            .sidebar
            .add_project(other.clone(), "elsewhere", &elsewhere)
            .unwrap();
        document.sidebar.threads[1].project_id = other;
    });
    core.storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: OTHER.into(),
            project_id: Some("p2".into()),
            project_root: Some(elsewhere.canonicalize().unwrap().display().to_string()),
            chat_role: Some("Orchestrator".into()),
            created_at_ns: 1,
            updated_at_ns: 2,
            ..Default::default()
        }])
        .unwrap();
    let both = format!(
        "{}{}",
        core.enabled_github(T),
        second(&elsewhere.display().to_string())
    );
    core.write_config(&both);
    host.observe().unwrap();
    assert!(current(&host, T).is_some());
    assert!(current(&host, OTHER).is_some());

    core.write_config(&format!("{both}[discord]\nbindings = 1\n"));

    assert_eq!(current(&host, T), None);
    assert_eq!(current(&host, OTHER), None);
}

// Given: a conflict that makes a binding ineligible
// When: the owner clears it
// Then: the binding is current again as it was, with nothing stored about the conflict
#[tokio::test]
async fn clearing_conflict_restores_without_stored_state() {
    let (core, host) = intake_core();
    let before = stored(&core);
    let generation = current(&host, T).unwrap().generation;
    core.write_config(&format!(
        "{}{}",
        core.enabled_github(T),
        discord(T, &core.project(), true)
    ));
    assert_eq!(current(&host, T), None);

    core.write_config(&core.enabled_github(T));

    assert_eq!(current(&host, T).unwrap().generation, generation);
    assert_eq!(stored(&core), before);
}

// Given: a designated thread that is a current GitHub intake
// When: the owner sends its first message over the wire
// Then: it starts as that intake, with one request
#[tokio::test(flavor = "multi_thread")]
async fn designated_current_thread_starts_with_intake_category() {
    let (mut core, _host) = intake_core();
    let generation = row(&core, "app").generation;

    let run = run_of(&core.send_text(T, "s1").unwrap());
    core.waiting(run).await;

    let saved = descriptor(&core, run);
    assert_eq!(saved["github_intake"], generation);
    assert_eq!(saved["category"], INTAKE_CATEGORY);
    assert_eq!(
        saved["project_root"],
        serde_json::to_value(core.project()).unwrap()
    );
    assert_eq!(
        core.runtime.saved_intake_kind(&run.to_string()),
        Some(IntakeKind::Github)
    );
    let starts = core
        .runtime
        .with_storage_reader(|db| db.thread_root_starts(T))
        .unwrap()
        .unwrap();
    assert_eq!(
        starts
            .iter()
            .map(|start| start.intake_generation.clone())
            .collect::<Vec<_>>(),
        [Some(format!("github:{generation}"))]
    );
    assert_eq!(core.requests.load(Ordering::SeqCst), 1);
}

// Given: a current GitHub intake resolved by the installed host
// When: a fork, attached skills or an automatic continuation arrive
// Then: each is refused in the intake's words and nothing is started
#[tokio::test]
async fn current_github_intake_refuses_fork_skills_and_automatic_resume() {
    let (mut core, _host) = intake_core();
    let message = ChatInput {
        project_root: None,
        ..core.input(T, "s1")
    };
    let commands = [
        HostCommand::ContinueChat(ContinueInput {
            project_root: None,
            thread_id: T.into(),
            composer_role: ComposerRole::Orchestrator,
            automatic: true,
        }),
        HostCommand::SendChat(ChatInput {
            fork_seed: Some(runtime::ChatForkSeed {
                source_run_id: "run-1".into(),
                context_len: 1,
            }),
            ..message.clone()
        }),
        HostCommand::SendChat(ChatInput {
            skills: vec!["skill".into()],
            ..message
        }),
    ];
    for command in commands {
        let events = core.host.service_mut().submit_authorized(command);
        let [HostEvent::ChatRejected { kind, reason, .. }] = events.as_slice() else {
            panic!("refused: {events:?}")
        };
        assert_eq!(*kind, RejectKind::Fenced);
        assert_eq!(
            reason,
            "The GitHub intake conversation is started or resumed by the owner only"
        );
    }
    assert_eq!(core.runtime.latest_chat_run(T).unwrap(), None);
    assert!(core.runtime.list_agents().is_empty());
    assert_eq!(core.requests.load(Ordering::SeqCst), 0);
}
