use super::provider_policy::{
    Activity, Decision, FetchTarget, FormState, Operation, classify, new_form,
};
use super::tests::{provider, provider_templates, revision};
use super::*;
use crate::core_client::{
    cache::Cache,
    features::{FeatureFrame, FeatureView, Selection, data::DataInbox},
};
use workbench_protocol::namespaces::settings::ProviderKind;

fn listing() -> SettingsSnapshot {
    let mut codex = provider("existing");
    codex.kind = ProviderKind::OpenaiCodex;
    codex.credential = workbench_protocol::namespaces::settings::CredentialRef::Keyring {
        service: "evorch".into(),
        account: "existing".into(),
    };
    SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: None,
        revision: revision('a'),
        applied_revision: None,
        apply_failure: None,
        document: String::new(),
        providers: vec![codex, provider("other")],
        problem: None,
        provider_templates: provider_templates(),
    }
}

fn opened(snapshot: &SettingsSnapshot) -> ProviderForm {
    let mut form = ProviderForm::from_view(&snapshot.providers[0]).expect("editable provider");
    form.based_on = Some(snapshot.revision.clone());
    form
}

#[test]
fn provider_form_operation_table() {
    use Operation::*;
    let list = listing();
    let bad = SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: None,
        problem: Some(SettingsProblem::InvalidConfig),
        ..list.clone()
    };
    let missing = SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: None,
        providers: vec![provider("other")],
        ..list.clone()
    };
    let mut fresh = new_form(&list, FormKind::Codex);
    fresh.based_on = Some(revision('a'));
    let mut colliding = fresh.clone();
    colliding.name = "existing".into();
    let mut stale_new = fresh.clone();
    stale_new.based_on = Some(revision('b'));
    stale_new.excluded = vec!["edit".into()];
    let clean = opened(&list);
    let mut edited = clean.clone();
    edited.excluded = vec!["edit".into()];
    let mut stale_clean = clean.clone();
    stale_clean.based_on = Some(revision('b'));
    let mut stale_edited = edited.clone();
    stale_edited.based_on = Some(revision('b'));
    let mut no_basis = edited.clone();
    no_basis.based_on = None;
    let mut orphan = edited.clone();
    orphan.deleted = true;
    let mut written = orphan.clone();
    written.saved = true;
    let target = FetchTarget::of(&list.providers[0]);
    let activity = Activity {
        fetch_target: Some(&target),
        can_start_login: true,
        ..Activity::default()
    };
    let ops = [
        Save,
        SaveAndSignIn,
        Reopen,
        Fetch,
        KeepAsNew,
        Add,
        Duplicate,
        Select("other"),
        Discard,
        CloseWithoutConfirmation,
        Reconcile,
        Account,
        FetchPanel,
    ];
    //                              save sign reopen fetch keep add dup select disc close auto acct panel
    let rows = [
        ("written", Some(&bad), Some(&written), "---------+---"),
        (
            "orphan / readable",
            Some(&list),
            Some(&orphan),
            "----+---+----",
        ),
        (
            "orphan / failed read",
            Some(&bad),
            Some(&orphan),
            "--------+----",
        ),
        ("no snapshot", None, Some(&edited), "--------+----"),
        (
            "problem (even with rows)",
            Some(&bad),
            Some(&edited),
            "--------+----",
        ),
        ("unknown, no form", None, None, "---------+---"),
        ("empty", Some(&list), None, "-----+-+-++--"),
        ("new / current", Some(&list), Some(&fresh), "++---+-+++---"),
        (
            "new / collision",
            Some(&list),
            Some(&colliding),
            "--------+----",
        ),
        (
            "new / stale",
            Some(&list),
            Some(&stale_new),
            "--+-----+----",
        ),
        (
            "saved / current / clean",
            Some(&list),
            Some(&clean),
            "---+-+++-+-++",
        ),
        (
            "saved / current / edited",
            Some(&list),
            Some(&edited),
            "++-+----+--++",
        ),
        (
            "saved / stale / clean",
            Some(&list),
            Some(&stale_clean),
            "--+--+++-+++-",
        ),
        (
            "saved / stale / edited",
            Some(&list),
            Some(&stale_edited),
            "+++-----+--+-",
        ),
        (
            "saved / no revision",
            Some(&list),
            Some(&no_basis),
            "--+-----+--+-",
        ),
        (
            "gone / clean",
            Some(&missing),
            Some(&clean),
            "-----+-++++--",
        ),
        (
            "gone / edited",
            Some(&missing),
            Some(&edited),
            "--------+-+--",
        ),
    ];
    for (name, snapshot, form, expected) in rows {
        let state = classify(snapshot, form, None, false, Some(&list));
        assert_eq!(expected.len(), ops.len(), "{name}");
        for (op, expected) in ops.into_iter().zip(expected.chars()) {
            assert_eq!(
                state.decide(op, form, &activity).allowed(),
                expected == '+',
                "{name} / {op:?}"
            );
        }
    }
}

#[test]
fn a_confirmed_write_and_an_unknown_list_both_take_precedence_over_the_deletion_flag() {
    let list = listing();
    let mut form = opened(&list);
    form.deleted = true;
    assert!(matches!(
        classify(Some(&list), Some(&form), Some("existing"), false, None).form,
        FormState::Orphan
    ));
    let bad = SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: None,
        problem: Some(SettingsProblem::Unreadable),
        ..list
    };
    let unknown = classify(Some(&bad), Some(&form), Some("existing"), false, None);
    assert_eq!(
        unknown.form,
        FormState::Unknown {
            has_form: true,
            was_deleted: true
        }
    );
    assert!(unknown.view().is_none() && unknown.list.is_none());
    form.saved = true;
    assert_eq!(
        classify(None, Some(&form), None, false, None).form,
        FormState::Written
    );
    assert_eq!(
        classify(None, None, None, true, None).form,
        FormState::Written
    );
}

#[test]
fn a_pending_save_defers_disappearance_and_a_running_fetch_only_blocks_another_fetch() {
    let list = listing();
    let form = opened(&list);
    let missing = SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: None,
        providers: Vec::new(),
        ..list.clone()
    };
    let gone = classify(Some(&missing), Some(&form), None, false, Some(&list));
    let saving = Activity {
        saving_provider: true,
        ..Activity::default()
    };
    assert!(matches!(
        gone.decide(Operation::Reconcile, Some(&form), &saving),
        Decision::DeferGone
    ));
    assert!(
        !gone
            .decide(Operation::Discard, Some(&form), &saving)
            .allowed()
    );

    let saved = classify(Some(&list), Some(&form), None, false, None);
    let target = FetchTarget::of(&list.providers[0]);
    let fetching = Activity {
        fetch_target: Some(&target),
        fetching: true,
        ..Activity::default()
    };
    assert!(
        !saved
            .decide(Operation::Fetch, Some(&form), &fetching)
            .allowed()
    );
    assert!(
        saved
            .decide(Operation::FetchPanel, Some(&form), &fetching)
            .allowed()
    );
    assert!(
        saved
            .decide(Operation::Select("other"), Some(&form), &fetching)
            .allowed()
    );
    assert!(
        !saved
            .decide(Operation::Select("missing"), Some(&form), &fetching)
            .allowed()
    );
}

#[test]
fn fetch_results_only_follow_the_connection_they_were_obtained_from() {
    let original = listing();
    let target = FetchTarget::of(&original.providers[0]);
    let activity = Activity {
        fetch_target: Some(&target),
        ..Activity::default()
    };
    let mut updated = original.clone();
    updated.revision = revision('b');
    updated.providers[0].models.clear();
    updated.providers[0].default_model = "changed-model".into();
    updated.providers[0].show_quota = !updated.providers[0].show_quota;
    let mut url = updated.clone();
    url.providers[0].base_url.push_str("/different");
    let mut credential = updated.clone();
    credential.providers[0].credential = provider("key").credential;
    let mut kind = updated.clone();
    kind.providers[0].kind = ProviderKind::OpenaiCompatible;
    let mut deleted = updated.clone();
    deleted.providers.remove(0);
    let mut problem = deleted.clone();
    problem.problem = Some(SettingsProblem::Unreadable);
    // The original name is still present in the rename row, but is no longer the selection.
    for (row, snapshot, selected, waiting, show, invalidate) in [
        (
            "models and quota only",
            &updated,
            "existing",
            false,
            true,
            false,
        ),
        (
            "write not reflected",
            &original,
            "existing",
            true,
            false,
            false,
        ),
        ("list unknown", &problem, "existing", false, false, false),
        ("renamed", &updated, "other", false, false, true),
        ("different URL", &url, "existing", false, false, true),
        (
            "different credential reference",
            &credential,
            "existing",
            false,
            false,
            true,
        ),
        ("different kind", &kind, "existing", false, false, true),
        ("deleted", &deleted, "existing", false, false, true),
        (
            "deletion observed during wait",
            &deleted,
            "existing",
            true,
            false,
            true,
        ),
    ] {
        let state = classify(Some(snapshot), None, Some(selected), waiting, None);
        assert_eq!(
            state
                .decide(Operation::FetchPanel, None, &activity)
                .allowed(),
            show,
            "{row}: display result"
        );
        assert_eq!(
            state
                .decide(Operation::InvalidateFetch, None, &activity)
                .allowed(),
            invalidate,
            "{row}: discard result"
        );
    }
}

#[test]
fn a_fetch_from_a_read_only_provider_is_detached_on_deletion_without_rendering() {
    let mut original = listing();
    original.providers[0].kind = ProviderKind::GithubCopilot;
    let mut feature = SettingsFeature {
        snapshot: Some(original.clone()),
        selected: Some("existing".into()),
        ..SettingsFeature::default()
    };
    let mut frame = FeatureFrame::default();
    dispatch(&mut feature, &mut frame, ProviderAction::FetchModels);
    let before = feature
        .fetch
        .as_ref()
        .expect("read-only provider can fetch")
        .operation
        .clone();
    let mut deleted = original.clone();
    deleted.providers.remove(0);
    feature.snapshot_arrived(deleted, false);
    feature.snapshot_arrived(original, false);
    assert!(
        feature.fetch.is_none(),
        "no result can reappear for the recreated provider"
    );
    dispatch(&mut feature, &mut frame, ProviderAction::FetchModels);
    assert_ne!(
        feature.fetch.expect("a new fetch is allowed").operation,
        before
    );
}

#[test]
fn forbidden_actions_cannot_send_commands_or_replace_the_draft_without_the_ui() {
    let list = listing();
    let mut edited = opened(&list);
    edited.excluded = vec!["edit".into()];
    let mut orphan = edited.clone();
    orphan.deleted = true;
    let mut new = new_form(&list, FormKind::Codex);
    new.based_on = Some(revision('a'));
    let bad = SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: None,
        problem: Some(SettingsProblem::Unreadable),
        ..list.clone()
    };
    for (snapshot, draft, forbidden) in [
        (
            Some(bad.clone()),
            edited.clone(),
            vec![
                ProviderAction::Reread,
                ProviderAction::FetchModels,
                ProviderAction::KeepAsNew,
                ProviderAction::RefreshCredentials,
            ],
        ),
        (
            None,
            edited.clone(),
            vec![
                ProviderAction::Reread,
                ProviderAction::FetchModels,
                ProviderAction::KeepAsNew,
            ],
        ),
        (
            Some(bad),
            new,
            vec![
                ProviderAction::Form(FormAction::Save),
                ProviderAction::SaveAndSignIn,
            ],
        ),
        (
            Some(list.clone()),
            orphan,
            vec![
                ProviderAction::Reread,
                ProviderAction::FetchModels,
                ProviderAction::Form(FormAction::Save),
                ProviderAction::SaveAndSignIn,
                ProviderAction::Delete("existing".into()),
            ],
        ),
        (Some(list), edited, vec![ProviderAction::KeepAsNew]),
    ] {
        let mut feature = SettingsFeature {
            snapshot,
            form: Some(draft.clone()),
            selected: Some("existing".into()),
            ..SettingsFeature::default()
        };
        let mut frame = FeatureFrame::default();
        for action in forbidden.into_iter().chain([
            ProviderAction::Add(FormKind::Codex),
            ProviderAction::Duplicate,
            ProviderAction::Select("other".into()),
        ]) {
            dispatch(&mut feature, &mut frame, action);
            assert_eq!(feature.form.as_ref(), Some(&draft));
            assert_eq!(feature.selected.as_deref(), Some("existing"));
        }
        assert!(frame.actions.is_empty());
    }
}

fn dispatch(feature: &mut SettingsFeature, frame: &mut FeatureFrame, action: ProviderAction) {
    let mut ctx = FeatureContext {
        feature: FeatureId::Settings,
        view: FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &[Capability::Commands, Capability::Queries],
            cache: &Cache::default(),
            selection: &Selection::default(),
        },
        frame,
        data: &mut DataInbox::default(),
    };
    feature.apply_provider_action(&mut ctx, action);
}

#[test]
fn a_snapshot_that_arrives_before_rename_completion_is_not_a_deletion() {
    for worked in [true, false] {
        let listed = listing();
        let mut draft = opened(&listed);
        draft.name = "renamed".into();
        let mut feature = SettingsFeature {
            snapshot: Some(listed.clone()),
            form: Some(draft.clone()),
            selected: Some("existing".into()),
            ..SettingsFeature::default()
        };
        let mut frame = FeatureFrame::default();
        dispatch(
            &mut feature,
            &mut frame,
            ProviderAction::Form(FormAction::Save),
        );
        let [request] = frame.actions.as_slice() else {
            panic!("expected one save")
        };
        let SettingsCommand::SaveProvider(save) = super::tests::settings_command(request) else {
            panic!("expected provider save")
        };
        let mut renamed = listed.clone();
        renamed.revision = revision('b');
        renamed.providers[0].name = "renamed".into();
        feature.snapshot_arrived(renamed.clone(), false);
        assert_eq!(
            feature.form.as_ref(),
            Some(&draft),
            "wait for the save to settle"
        );
        if !worked {
            // A different client puts the old name back before the failure comes in.
            feature.snapshot_arrived(listed, false);
        }
        let mut outcome = super::tests::view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            if worked {
                OperationState::Ready
            } else {
                OperationState::Failed {
                    code: ErrorCode::StaleRevision,
                }
            },
        );
        outcome.revision = worked.then(|| revision('b'));
        feature.operation_update(outcome);
        let state = feature.provider_state(feature.snapshot.as_ref());
        if worked {
            assert_eq!(state.form, FormState::Written);
            assert!(!feature.form.as_ref().expect("kept until refresh").deleted);
            feature.snapshot_arrived(renamed.clone(), true);
            feature.ensure_selection(Some(&renamed), false);
            let state = feature.provider_state(feature.snapshot.as_ref());
            assert_eq!(state.view().map(|view| view.name.as_str()), Some("renamed"));
        } else {
            assert_eq!(state.form, FormState::Orphan);
            assert!(state.view().is_none());
            assert_eq!(
                feature.form.as_ref().expect("kept after rejection").name,
                "renamed"
            );
        }
    }
}

#[test]
fn subscription_actions_follow_the_current_core_and_drop_stale_results() {
    let mut list = listing();
    let kind = FormKind::ClaudeSubscription;
    let draft = new_form(&list, kind);
    let target = FetchTarget::of_draft(&draft);
    let activity = Activity {
        fetch_target: Some(&target),
        ..Activity::default()
    };
    assert!(classify(Some(&list), None, None, false, None).offers(kind));
    list.provider_templates
        .retain(|t| t.kind != ProviderKind::AnthropicSubscription);
    let state = classify(Some(&list), Some(&draft), None, false, None);
    assert!(!state.offers(kind));
    assert!(state.offers(FormKind::ClaudeApi));
    for op in [
        Operation::Save,
        Operation::SaveAndSignIn,
        Operation::Edit,
        Operation::Fetch,
        Operation::FetchPanel,
        Operation::KeepAsNew,
    ] {
        assert!(
            !state.decide(op, Some(&draft), &activity).allowed(),
            "{op:?}"
        );
    }
    for op in [Operation::InvalidateFetch, Operation::Discard] {
        assert!(state.decide(op, Some(&draft), &activity).allowed());
    }
    list.providers[0].kind = ProviderKind::AnthropicSubscription;
    let saved = classify(Some(&list), None, Some("existing"), false, None);
    assert!(saved.decide(Operation::Delete, None, &activity).allowed());
    assert!(
        !saved
            .decide(Operation::Duplicate, None, &activity)
            .allowed()
    );
    let mut feature = SettingsFeature {
        snapshot: Some(list),
        ..SettingsFeature::default()
    };
    let mut frame = FeatureFrame::default();
    dispatch(&mut feature, &mut frame, ProviderAction::Add(kind));
    assert!(feature.form.is_none());
    assert!(frame.actions.is_empty());
}
