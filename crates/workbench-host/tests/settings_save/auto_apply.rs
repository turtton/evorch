//! Every save of the user configuration applies itself (#1750): the saved file is what the next
//! request uses, a failed apply keeps the file and says which revision was written, and a save
//! that changes nothing the runs use does not reload.
use super::*;

const FILE: &str = "version = 3\n\
[providers.local]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['m', 'n']\n\
default_model = 'm'\n\
\n\
[routing.routes]\n\
fast = [{ profile = 'local' }]\n\
slow = [{ profile = 'local', model = 'n' }]\n\
spare = [{ profile = 'local' }]\n\
\n\
[agents.explorer]\n\
models = [{ route = 'fast' }]\n";

fn candidate() -> RouteCandidate {
    RouteCandidate {
        provider_profile: "local".into(),
        model: None,
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

type Row = (
    &'static str,
    fn(&SettingsRevision) -> SettingsCommand,
    fn(&str) -> bool,
);

/// One change of each applying command, each quoting the revision the previous one left.
fn rows() -> [Row; 9] {
    [
        (
            "document",
            |revision| {
                SettingsCommand::SaveDocument(SaveDocument {
                    operation_id: op("a1-document"),
                    expected_revision: revision.clone(),
                    text: format!("{FILE}# doc\n"),
                })
            },
            |text| text.contains("# doc"),
        ),
        (
            "provider",
            |revision| save_provider("a1-provider", revision.clone(), provider("added", "a")),
            |text| text.contains("[providers.added]"),
        ),
        (
            "limit",
            |revision| {
                SettingsCommand::SaveProviderRequestLimit(SaveProviderRequestLimit {
                    operation_id: op("a1-limit"),
                    expected_revision: revision.clone(),
                    name: "local".into(),
                    max_concurrent_requests: Some(3),
                })
            },
            |text| text.contains("max_concurrent_requests = 3"),
        ),
        (
            "delete provider",
            |revision| {
                SettingsCommand::DeleteProvider(DeleteProvider {
                    operation_id: op("a1-delete"),
                    expected_revision: revision.clone(),
                    name: "added".into(),
                })
            },
            |text| !text.contains("[providers.added]"),
        ),
        (
            "routing",
            |revision| {
                SettingsCommand::SaveRouting(SaveRouting {
                    operation_id: op("a1-routing"),
                    expected_revision: revision.clone(),
                    profile: "default".into(),
                    edits: vec![RouteEdit {
                        original_name: None,
                        name: "extra".into(),
                        candidates: vec![candidate()],
                    }],
                })
            },
            |text| text.contains("extra"),
        ),
        (
            "delete route",
            |revision| {
                SettingsCommand::DeleteRoute(DeleteRoute {
                    operation_id: op("a1-delete-route"),
                    expected_revision: revision.clone(),
                    profile: "default".into(),
                    name: "spare".into(),
                })
            },
            |text| !text.contains("spare"),
        ),
        (
            "role binding",
            |revision| {
                SettingsCommand::SaveRoleBinding(Box::new(SaveRoleBinding {
                    operation_id: op("a1-role"),
                    expected_revision: revision.clone(),
                    profile: "default".into(),
                    role: "explorer".into(),
                    binding: BindingValue {
                        models: vec![ChainEntry {
                            when_unavailable: Default::default(),
                            preset: None,
                            route: "slow".into(),
                            reasoning_effort: None,
                        }],
                        ..BindingValue::default()
                    },
                    categories: vec![],
                }))
            },
            |text| text.contains("slow") && text.contains("[agents.explorer]"),
        ),
        (
            "create profile",
            |revision| {
                SettingsCommand::CreateRoleProfile(CreateRoleProfile {
                    operation_id: op("a1-create-profile"),
                    expected_revision: revision.clone(),
                    source: "default".into(),
                    name: "alt".into(),
                })
            },
            |text| text.contains("alt"),
        ),
        (
            "delete profile",
            |revision| {
                SettingsCommand::DeleteRoleProfile(DeleteRoleProfile {
                    operation_id: op("a1-delete-profile"),
                    expected_revision: revision.clone(),
                    name: "alt".into(),
                })
            },
            |text| !text.contains("alt"),
        ),
    ]
}

// Given: an applied core
// When: each of the nine saving commands changes something
// Then: it is Ready, the hook ran once and composed the file as saved, the file is applied, and
//       the applied snapshot was announced before the operation completed
#[tokio::test(flavor = "multi_thread")]
async fn every_applying_save_ends_applied_by_itself() {
    let mut f = Fixture::new(FILE);
    for (name, command, changed) in rows() {
        let revision = f.snapshot().revision;
        let command = command(&revision);
        let id = match &command {
            SettingsCommand::SaveDocument(c) => c.operation_id.clone(),
            SettingsCommand::SaveProvider(c) => c.operation_id.clone(),
            SettingsCommand::SaveProviderRequestLimit(c) => c.operation_id.clone(),
            SettingsCommand::DeleteProvider(c) => c.operation_id.clone(),
            SettingsCommand::SaveRouting(c) => c.operation_id.clone(),
            SettingsCommand::DeleteRoute(c) => c.operation_id.clone(),
            SettingsCommand::SaveRoleBinding(c) => c.operation_id.clone(),
            SettingsCommand::CreateRoleProfile(c) => c.operation_id.clone(),
            SettingsCommand::DeleteRoleProfile(c) => c.operation_id.clone(),
            other => panic!("{other:?}"),
        };
        let calls = f.reload.calls.load(Ordering::SeqCst);
        let mut events = subscribe(&f);
        f.run(command).unwrap();
        let view = f.settings.wait_operation(&id).await.unwrap();
        assert_eq!(
            view.operation.state,
            OperationState::Ready,
            "{name}: {:?}",
            view.message
        );
        assert_eq!(f.reload.calls.load(Ordering::SeqCst), calls + 1, "{name}");
        assert!(changed(&f.file()), "{name}: {}", f.file());
        assert_eq!(
            f.reload.composed.lock().unwrap().last(),
            Some(&f.file()),
            "{name}"
        );
        let snapshot = f.snapshot();
        assert_eq!(
            snapshot.applied_revision.as_ref(),
            Some(&snapshot.revision),
            "{name}"
        );
        assert!(!snapshot.pending_apply(), "{name}");
        assert_eq!(view.revision.as_ref(), Some(&snapshot.revision), "{name}");
        assert_eq!(
            last_announced(&mut events, 1).await,
            Some((snapshot.revision.clone(), Some(snapshot.revision))),
            "{name}: the applied snapshot comes before the completion"
        );
    }
}

// Given: a hook that fails
// When: a provider save and a document save are made
// Then: each ends Failed with the hook's reason and the written revision, the file holds the
//       change, the snapshot is saved but not applied with the reason kept, and one reload that
//       works later applies it, after which the next save succeeds and the failure is gone
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_apply_keeps_the_saved_file_and_says_which_revision_it_wrote() {
    let mut f = Fixture::new(FILE);
    f.reload.fail.store(true, Ordering::SeqCst);
    for (id, document) in [("a2-provider", false), ("a2-document", true)] {
        let revision = f.snapshot().revision;
        let state = if document {
            f.save_document(id, &format!("{FILE}# {id}\n")).await
        } else {
            f.finish(id, save_provider(id, revision, provider("added", "a")))
                .await
        };
        assert_eq!(
            state,
            OperationState::Failed {
                code: ErrorCode::Internal
            },
            "{id}"
        );
        let view = f.settings.operation(&op(id)).unwrap();
        let snapshot = f.snapshot();
        assert!(
            view.message.unwrap().contains("a project did not load"),
            "{id}"
        );
        assert_eq!(view.revision.as_ref(), Some(&snapshot.revision), "{id}");
        assert_eq!(snapshot.document, f.file(), "{id}");
        assert_eq!(snapshot.applied_revision, None, "{id}");
        assert!(snapshot.apply_failure.is_some(), "{id}");
        assert!(snapshot.pending_apply(), "{id}");
    }
    assert!(f.file().contains("# a2-document"));

    f.reload.fail.store(false, Ordering::SeqCst);
    let reloaded = f
        .finish(
            "a2-reload",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("a2-reload"),
            }),
        )
        .await;
    assert_eq!(reloaded, OperationState::Ready);
    let snapshot = f.snapshot();
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));
    assert_eq!(snapshot.apply_failure, None);

    assert_eq!(
        f.save_document("a2-next", &format!("{FILE}# next\n")).await,
        OperationState::Ready
    );
    assert_eq!(f.snapshot().apply_failure, None);
}

// Given: an applied core and a provider whose models stay as they are
// When: only the quota switch is saved, and then the same save after a failed apply
// Then: the first needs no reload; the second reloads and ends applied
#[tokio::test(flavor = "multi_thread")]
async fn a_quota_only_save_reloads_only_a_core_that_is_not_applied() {
    let mut f = Fixture::new(QUOTA_FILE);
    let revision = f.snapshot().revision;
    assert_eq!(
        f.finish(
            "a3-first",
            edit_provider("a3-first", revision, codex(Some(false)))
        )
        .await,
        OperationState::Ready
    );
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 0);
    assert!(applied(&f));

    f.reload.fail.store(true, Ordering::SeqCst);
    let mut changed = codex(Some(false));
    if let ProviderInput::Codex { models, .. } = &mut changed {
        models.push(model("gpt-5.5", true));
    }
    let revision = f.snapshot().revision;
    assert_eq!(
        f.finish(
            "a3-fail",
            edit_provider("a3-fail", revision, changed.clone())
        )
        .await,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    f.reload.fail.store(false, Ordering::SeqCst);
    let calls = f.reload.calls.load(Ordering::SeqCst);
    if let ProviderInput::Codex { show_quota, .. } = &mut changed {
        *show_quota = Some(true);
    }
    let revision = f.snapshot().revision;
    assert_eq!(
        f.finish("a3-second", edit_provider("a3-second", revision, changed))
            .await,
        OperationState::Ready
    );
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), calls + 1);
    assert!(applied(&f));
}

// Given: a core whose last apply failed and a request limit the file already has
// When: the same limit is saved, with a hook that fails and with one that works
// Then: nothing is written, so the failure names no revision; the working hook ends Ready applied
#[tokio::test(flavor = "multi_thread")]
async fn an_unchanged_limit_saved_over_a_failed_apply_reloads_without_naming_a_revision() {
    let mut f = Fixture::new(FILE);
    let unchanged = |id: &str, f: &Fixture| {
        SettingsCommand::SaveProviderRequestLimit(SaveProviderRequestLimit {
            operation_id: op(id),
            expected_revision: f.snapshot().revision,
            name: "local".into(),
            max_concurrent_requests: None,
        })
    };
    // An applied core: no reload for a value that is already there.
    let command = unchanged("a4-applied", &f);
    assert_eq!(f.finish("a4-applied", command).await, OperationState::Ready);
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 0);

    f.reload.fail.store(true, Ordering::SeqCst);
    let revision = f.snapshot().revision;
    let state = f
        .finish(
            "a4-save",
            save_provider("a4-save", revision, provider("added", "a")),
        )
        .await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    let calls = f.reload.calls.load(Ordering::SeqCst);
    let written = f.file();

    let command = unchanged("a4-fails", &f);
    assert_eq!(
        f.finish("a4-fails", command).await,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    assert_eq!(
        f.settings.operation(&op("a4-fails")).unwrap().revision,
        None
    );
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), calls + 1);
    assert_eq!(f.file(), written);

    f.reload.fail.store(false, Ordering::SeqCst);
    let command = unchanged("a4-works", &f);
    assert_eq!(f.finish("a4-works", command).await, OperationState::Ready);
    assert!(applied(&f));
}
