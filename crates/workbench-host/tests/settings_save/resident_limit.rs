//! The core-wide limit on resident Claude Agent SDK sessions through the production command path:
//! one operation writes the file and reloads the models, the snapshot shows the saved value next
//! to the one the running core uses, and a refused or failed save says what happened to the file.
use super::claude_api::drop_in;
use super::*;

const CLAUDE: &str = "version = 3\n\
# my Claude\n\
[providers.claude]\n\
type = 'anthropic-subscription'\n";

/// The same profile with its limit written (the way a save leaves it).
const CLAUDE_4: &str = "version = 3\n\
# my Claude\n\
[providers.claude]\n\
type = 'anthropic-subscription'\n\
backend = { type = \"agent-sdk\", max_resident_sessions = 4 }\n";

fn limit_command(id: &str, expected: SettingsRevision, limit: u32) -> SettingsCommand {
    SettingsCommand::SaveResidentSessionLimit(SaveResidentSessionLimit {
        operation_id: op(id),
        expected_revision: expected,
        max_resident_sessions: limit,
    })
}

async fn set_limit(f: &mut Fixture, id: &str, limit: u32) -> OperationState {
    let expected = f.snapshot().revision;
    f.finish(id, limit_command(id, expected, limit)).await
}

/// A fixture whose file is applied: the way a core is when a person opens the screen.
async fn applied_fixture(text: &str) -> Fixture {
    let mut f = Fixture::new(text);
    let state = f
        .finish(
            "reload-0",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-0"),
            }),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    assert!(applied(&f));
    // The hook left a permit behind; a test that waits for its own reload must not take it.
    f.reload.entered.notified().await;
    f
}

/// A change another editor made to the file, read by the core: saved, and not applied.
async fn edit_outside(f: &mut Fixture, id: &str, text: &str) {
    std::fs::write(f.dir.path().join("config.toml"), text).unwrap();
    let state = f
        .finish(
            id,
            SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: op(id),
            }),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    assert!(!applied(f));
}

fn view(f: &Fixture) -> ResidentSessionsView {
    f.snapshot()
        .resident_sessions
        .expect("an Agent SDK profile")
}

fn calls(f: &Fixture) -> usize {
    f.reload.calls.load(Ordering::SeqCst)
}

fn composed_last(f: &Fixture) -> String {
    f.reload.composed.lock().unwrap().last().cloned().unwrap()
}

fn written_revision(f: &Fixture, id: &str) -> Option<SettingsRevision> {
    f.settings.operation(&op(id)).unwrap().revision
}

// Given: an applied file whose Claude profile names no limit
// When: the limit is saved
// Then: one operation writes only the limit line, reloads once, and ends Ready with the saved and
//       running values equal and the file applied
#[tokio::test(flavor = "multi_thread")]
async fn saving_the_limit_writes_reloads_and_applies_it_in_one_operation() {
    let mut f = applied_fixture(CLAUDE).await;
    assert_eq!(view(&f).saved, config::DEFAULT_MAX_RESIDENT_SESSIONS);
    assert_eq!(
        view(&f).running,
        Some(config::DEFAULT_MAX_RESIDENT_SESSIONS)
    );
    let reloads = calls(&f);

    assert_eq!(set_limit(&mut f, "set", 4).await, OperationState::Ready);

    assert_eq!(f.file(), CLAUDE_4);
    assert_eq!(calls(&f), reloads + 1);
    assert_eq!(composed_last(&f), CLAUDE_4);
    assert!(applied(&f));
    let snapshot = f.snapshot();
    assert_eq!(written_revision(&f, "set"), Some(snapshot.revision.clone()));
    assert_eq!(snapshot.applied_revision, Some(snapshot.revision));
    assert_eq!(
        snapshot.resident_sessions,
        Some(ResidentSessionsView {
            saved: 4,
            running: Some(4),
            set_by: vec!["claude".into()],
            profiles: vec!["claude".into()],
        })
    );
}

// Given: the limit saved, applied and running
// When: the same value is saved again
// Then: nothing is written and nothing is reloaded
#[tokio::test(flavor = "multi_thread")]
async fn saving_the_value_the_core_already_uses_writes_and_reloads_nothing() {
    let mut f = applied_fixture(CLAUDE_4).await;
    let reloads = calls(&f);
    let revision = f.snapshot().revision;
    assert_eq!(view(&f).running, Some(4));

    assert_eq!(set_limit(&mut f, "same", 4).await, OperationState::Ready);

    assert_eq!(calls(&f), reloads);
    assert_eq!(f.file(), CLAUDE_4);
    assert_eq!(f.snapshot().revision, revision);
    assert_eq!(written_revision(&f, "same"), Some(revision));
}

// Given: a reload that fails
// When: the limit is saved
// Then: the operation fails carrying the written revision, the file holds the limit, the applied
//       state is unknown with the reason, and the running value is the old one until a reload
//       succeeds
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_reload_keeps_the_saved_value_and_the_old_running_value() {
    let mut f = applied_fixture(CLAUDE_4).await;
    f.reload.fail.store(true, Ordering::SeqCst);

    let state = set_limit(&mut f, "set", 5).await;

    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    assert!(
        f.file().contains("max_resident_sessions = 5"),
        "{}",
        f.file()
    );
    let snapshot = f.snapshot();
    assert_eq!(written_revision(&f, "set"), Some(snapshot.revision.clone()));
    assert_eq!(snapshot.applied_revision, None);
    assert!(snapshot.apply_failure.is_some());
    assert_eq!(view(&f).saved, 5);
    assert_eq!(view(&f).running, Some(4));

    f.reload.fail.store(false, Ordering::SeqCst);
    let state = f
        .finish(
            "reload-1",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-1"),
            }),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    assert_eq!(view(&f).running, Some(5));
}

// Given: an applied file
// When: a save quotes an old revision, and one asks for 0
// Then: the stale one fails without writing or reloading, and 0 is refused when the command is
//       accepted
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_or_zero_limit_writes_and_reloads_nothing() {
    let mut f = applied_fixture(CLAUDE).await;
    let old = f.snapshot().revision;
    assert_eq!(set_limit(&mut f, "first", 4).await, OperationState::Ready);
    let reloads = calls(&f);
    let before = f.file();

    let state = f
        .finish("stale", limit_command("stale", old.clone(), 6))
        .await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::StaleRevision
        }
    );
    assert_eq!(written_revision(&f, "stale"), None);

    let refused = f.run(limit_command("zero", old, 0)).unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);

    assert_eq!(f.file(), before);
    assert_eq!(calls(&f), reloads);
}

// Given: a drop-in that sets the limit for the profile
// When: the limit is saved
// Then: it is refused naming the drop-in, and nothing is written or reloaded
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_another_layer_sets_is_refused_without_a_write_or_a_reload() {
    let mut f = applied_fixture(CLAUDE).await;
    drop_in(
        &mut f,
        "limits",
        "[providers.claude]\nbackend = { type = 'agent-sdk', max_resident_sessions = 2 }\n",
    )
    .await;
    assert_eq!(view(&f).saved, 2);
    let reloads = calls(&f);
    let before = f.file();

    let state = set_limit(&mut f, "set", 6).await;

    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    let message = f.message.clone().unwrap_or_default();
    assert!(message.contains("limits.toml"), "{message}");
    assert_eq!(written_revision(&f, "set"), None);
    assert_eq!(f.file(), before);
    assert_eq!(calls(&f), reloads);
}

// Given: a reload that is held while it composes the models
// When: a document save is submitted after the limit save started its reload
// Then: the document save waits, the hook composed the file holding the new limit first, and the
//       document save, which applies itself, is composed after it
#[tokio::test(flavor = "multi_thread")]
async fn a_document_save_waits_for_the_reload_the_limit_save_started() {
    let mut f = applied_fixture(CLAUDE).await;
    let revision = f.snapshot().revision;
    let composed_before = f.reload.composed.lock().unwrap().len();
    *f.reload.held.lock().unwrap() = true;
    f.run(limit_command("set", revision.clone(), 4)).unwrap();
    f.reload.entered.notified().await;

    f.run(SettingsCommand::SaveDocument(SaveDocument {
        operation_id: op("doc"),
        expected_revision: f.snapshot().revision,
        text: format!("{CLAUDE_4}# later\n"),
    }))
    .unwrap();
    assert_eq!(
        f.settings.operation(&op("doc")).unwrap().operation.state,
        OperationState::Pending
    );
    assert_eq!(f.file(), CLAUDE_4, "the document save waits for the reload");

    *f.reload.held.lock().unwrap() = false;
    f.reload.released.notify_all();
    let set = f.settings.wait_operation(&op("set")).await.unwrap();
    let doc = f.settings.wait_operation(&op("doc")).await.unwrap();
    assert_eq!(set.operation.state, OperationState::Ready);
    assert_eq!(doc.operation.state, OperationState::Ready);
    assert_eq!(f.file(), format!("{CLAUDE_4}# later\n"));
    assert_eq!(
        f.reload.composed.lock().unwrap()[composed_before..],
        [CLAUDE_4.to_owned(), format!("{CLAUDE_4}# later\n")]
    );
    assert!(applied(&f));
}

// Given: no Claude profile on the Agent SDK, then an SDK profile next to a plain provider
// When: the snapshot is read
// Then: there is no view, then the view lists the SDK profile only (nobody sets the limit)
#[tokio::test(flavor = "multi_thread")]
async fn the_view_lists_the_agent_sdk_profiles_and_who_sets_the_limit() {
    let f = Fixture::new(&format!("version = 3\n{PROVIDER}"));
    assert_eq!(f.snapshot().resident_sessions, None);

    let f = Fixture::new(&format!("{CLAUDE}{PROVIDER}"));
    assert_eq!(
        f.snapshot().resident_sessions,
        Some(ResidentSessionsView {
            saved: config::DEFAULT_MAX_RESIDENT_SESSIONS,
            running: Some(config::DEFAULT_MAX_RESIDENT_SESSIONS),
            set_by: vec![],
            profiles: vec!["claude".into()],
        })
    );
}

// Given: a saved change that no reload applied yet (made by another editor)
// When: the limit is saved
// Then: the reload applies both, and the file is applied with the new limit running
#[tokio::test(flavor = "multi_thread")]
async fn saving_the_limit_applies_other_saved_changes_too() {
    let mut f = applied_fixture(CLAUDE).await;
    let with_local = format!("{CLAUDE}{PROVIDER}");
    edit_outside(&mut f, "outside", &with_local).await;
    let reloads = calls(&f);

    assert_eq!(set_limit(&mut f, "set", 4).await, OperationState::Ready);

    assert_eq!(calls(&f), reloads + 1);
    let composed = composed_last(&f);
    assert!(composed.contains("[providers.local]"), "{composed}");
    assert!(composed.contains("max_resident_sessions = 4"), "{composed}");
    assert!(applied(&f));
    assert_eq!(view(&f).running, Some(4));
}

// Given: a saved change that is not applied, and a limit the file already has
// When: the same limit is saved, with a reload that fails and with one that succeeds
// Then: nothing is written either time; the failing reload fails the operation without a
//       revision, and the other ends Ready with the quoted revision after one reload
#[tokio::test(flavor = "multi_thread")]
async fn saving_the_same_limit_still_reloads_a_file_that_is_not_applied() {
    let mut f = applied_fixture(CLAUDE_4).await;
    let with_local = format!("{CLAUDE_4}{PROVIDER}");
    edit_outside(&mut f, "outside", &with_local).await;
    let revision = f.snapshot().revision;
    let reloads = calls(&f);

    f.reload.fail.store(true, Ordering::SeqCst);
    let state = set_limit(&mut f, "fails", 4).await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    assert_eq!(written_revision(&f, "fails"), None);
    assert_eq!(f.file(), with_local);
    assert_eq!(calls(&f), reloads + 1);

    f.reload.fail.store(false, Ordering::SeqCst);
    assert_eq!(set_limit(&mut f, "ok", 4).await, OperationState::Ready);
    assert_eq!(written_revision(&f, "ok"), Some(revision));
    assert_eq!(calls(&f), reloads + 2);
    assert!(applied(&f));
}

// Given: a file applied with the limit 4, a document save that changed it to 1 (not applied)
// When: the limit 4 is saved, which writes the bytes that were applied before
// Then: the revision equals the applied one, and the reload still runs once
#[tokio::test(flavor = "multi_thread")]
async fn a_save_that_wrote_reloads_even_when_the_written_file_was_applied_before() {
    let mut f = applied_fixture(CLAUDE_4).await;
    let applied_revision = f.snapshot().revision;
    let changed = CLAUDE_4.replace("= 4 }", "= 1 }");
    assert_eq!(
        f.save_document("doc", &changed).await,
        OperationState::Ready
    );
    assert_ne!(f.snapshot().revision, applied_revision);
    let reloads = calls(&f);

    assert_eq!(set_limit(&mut f, "set", 4).await, OperationState::Ready);

    assert_eq!(f.file(), CLAUDE_4);
    assert_eq!(f.snapshot().revision, applied_revision);
    assert_eq!(calls(&f), reloads + 1);
    assert_eq!(view(&f).running, Some(4));
    assert!(applied(&f));
}

// Given: an applied file with the limit 4 while the running core uses 7 (a reload path that does
//        not update the applied revision)
// When: the limit 4 is saved
// Then: nothing is written, yet the reload runs once and the running value becomes 4
#[tokio::test(flavor = "multi_thread")]
async fn a_running_value_that_differs_from_an_applied_file_is_reloaded() {
    let mut f = applied_fixture(CLAUDE_4).await;
    f.reload.running.store(7, Ordering::SeqCst);
    assert_eq!(view(&f).running, Some(7));
    let reloads = calls(&f);
    let revision = f.snapshot().revision;

    assert_eq!(set_limit(&mut f, "set", 4).await, OperationState::Ready);

    assert_eq!(f.file(), CLAUDE_4);
    assert_eq!(written_revision(&f, "set"), Some(revision));
    assert_eq!(calls(&f), reloads + 1);
    assert_eq!(view(&f).running, Some(4));
}
