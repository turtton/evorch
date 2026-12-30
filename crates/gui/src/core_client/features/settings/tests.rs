//! The settings feature drawn headless: a save quotes the revision its draft
//! was made from, the outcome comes back as an event or a query, and nothing
//! is sent twice.
use super::*;
use crate::core_client::features::execution::tests::{
    Screen, answer, asked, command_of, ok_command, query_of, screen,
};
use crate::core_client::features::{FeatureError, FeatureReply};
use egui::accesskit::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use workbench_protocol::{
    commands::CommandReply,
    namespaces::settings::{CredentialRef, ModelKind, ModelView, ProviderKind, ProviderTemplate},
    operation::OperationView,
    wire::Revision,
};

const DOCUMENT: &str = "version = 3\n";

pub(super) fn revision(c: char) -> SettingsRevision {
    SettingsRevision::new(c.to_string().repeat(64)).unwrap()
}

/// What the core offers for a new provider of each kind, as the screens read it from the snapshot.
pub(in crate::core_client::features) fn provider_templates() -> Vec<ProviderTemplate> {
    let template = |kind, prefix: &str, base_url: &str, model: &str| ProviderTemplate {
        kind,
        name_prefix: prefix.into(),
        base_url: base_url.into(),
        models: if model.is_empty() {
            vec![]
        } else {
            vec![model.into()]
        },
        default_model: model.into(),
        credential_env: None,
    };
    let gateway = |kind, prefix: &str, base_url: &str, model: &str, env: &str| ProviderTemplate {
        credential_env: Some(env.into()),
        ..template(kind, prefix, base_url, model)
    };
    vec![
        template(ProviderKind::OpenaiCompatible, "openai-compat", "", ""),
        template(
            ProviderKind::Openai,
            "openai",
            "https://api.openai.com/v1",
            "gpt-5",
        ),
        template(
            ProviderKind::OpenaiCodex,
            "codex",
            "https://chatgpt.example.test/codex",
            "gpt-5-codex",
        ),
        template(
            ProviderKind::AnthropicSubscription,
            "claude",
            "https://claude.example.test",
            "claude-sonnet",
        ),
        template(
            ProviderKind::Cursor,
            "cursor",
            "https://cursor.example.test",
            "cursor-model",
        ),
        template(
            ProviderKind::KimiSubscription,
            "kimi",
            "https://kimi.example.test/v1",
            "kimi-k2",
        ),
        gateway(
            ProviderKind::OpencodeGo,
            "opencode-go",
            "https://opencode.example.test/go",
            "kimi-k3",
            "OPENCODE_API_KEY",
        ),
        gateway(
            ProviderKind::Neuralwatt,
            "neuralwatt",
            "https://neuralwatt.example.test/v1",
            "nw-small",
            "NEURALWATT_API_KEY",
        ),
        gateway(
            ProviderKind::Openrouter,
            "openrouter",
            "https://openrouter.example.test/api/v1",
            "openrouter/auto",
            "OPENROUTER_API_KEY",
        ),
    ]
}

pub(super) fn provider(name: &str) -> ProviderView {
    ProviderView {
        name: name.into(),
        kind: ProviderKind::OpenaiCompatible,
        base_url: "https://llm.example.invalid/v1".into(),
        credential: CredentialRef::Env { var: "KEY".into() },
        models: vec![ModelView {
            id: "m".into(),
            enabled: true,
            kind: ModelKind::Chat,
            context_override: None,
        }],
        excluded_models: vec![],
        default_model: "m".into(),
        show_quota: false,
        quota_supported: false,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        supports_fast: false,
    }
}

pub(super) fn snapshot(saved: char, applied: char) -> FeatureReply {
    snapshot_of(saved, Some(applied), None)
}

fn snapshot_of(saved: char, applied: Option<char>, failure: Option<&str>) -> FeatureReply {
    snapshot_with(saved, applied, failure, DOCUMENT)
}

pub(super) fn snapshot_with(
    saved: char,
    applied: Option<char>,
    failure: Option<&str>,
    document: &str,
) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
        SettingsSnapshot {
            include_notices: Vec::new(),
            resident_sessions: None,
            revision: revision(saved),
            applied_revision: applied.map(revision),
            apply_failure: failure.map(str::to_owned),
            document: document.into(),
            providers: vec![provider("local")],
            problem: None,
            provider_templates: provider_templates(),
        },
    )))))
}

pub(super) fn view(
    id: &OperationId,
    kind: SettingsOperationKind,
    state: OperationState,
) -> SettingsOperationView {
    SettingsOperationView {
        route_append: None,
        operation: OperationView {
            operation_id: id.clone(),
            state,
            revision: Revision(1),
            result: None,
        },
        kind,
        revision: None,
        message: None,
    }
}

pub(super) fn command_reply(view: SettingsOperationView) -> FeatureReply {
    FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Settings(
        SettingsResult::Operation(view),
    ))))
}

pub(super) fn completed(view: SettingsOperationView) -> UiEvent {
    UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation: view })
}

/// A screen that has read the snapshot (saved `a`, applied `applied`).
pub(super) fn loaded(applied: char) -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    assert_eq!(first.len(), 1);
    assert!(matches!(
        query_of(&first[0]),
        Query::Settings(SettingsQuery::GetSettingsSnapshot {})
    ));
    answer(&mut screen, first[0].tag, snapshot('a', applied));
    screen
}

/// A screen whose last apply failed, with Model Settings open: "Try again" is drawn there and
/// nowhere else.
pub(super) fn failed_apply() -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    answer(
        &mut screen,
        first[0].tag,
        snapshot_of('a', None, Some("the project did not load")),
    );
    open_modal(&mut screen, "Providers");
    screen
}

pub(super) fn settings_command(
    action: &crate::core_client::features::FeatureAction,
) -> &SettingsCommand {
    let Command::Settings(command) = command_of(action) else {
        panic!("a settings command was expected");
    };
    command
}

/// Opens Model Settings on the section named `tab`, as the ⚙ menu does: the modal is the
/// feature's overlay, so no button of the Config file tab is pressed.
pub(super) fn open_modal(screen: &mut Harness<'static, Screen>, tab: &str) {
    let tab = match tab {
        "Providers" => SettingsTab::Providers,
        "Routing" => SettingsTab::Routing,
        "Agent roles" => SettingsTab::AgentRoles,
        other => panic!("no such section: {other}"),
    };
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
        .open_modal(tab);
    screen.run();
    if tab == SettingsTab::Providers {
        // The credential status is asked for when Providers is shown; these tests are about
        // what the settings ask.
        let _ = asked(screen);
    }
}

/// What the screen asked since the last call, without the questions of the credential
/// controller.
pub(super) fn settings_asked(
    screen: &mut Harness<'static, Screen>,
) -> Vec<crate::core_client::features::FeatureAction> {
    asked(screen)
        .into_iter()
        .filter(|action| {
            !matches!(
                &action.request,
                crate::core_client::features::FeatureRequest::Query(
                    Query::Auth(_) | Query::Settings(SettingsQuery::GetFeatureSettings {})
                )
            )
        })
        .collect()
}

/// Chooses the provider named `name` in the list.
pub(super) fn select_provider(screen: &mut Harness<'static, Screen>, name: &str) {
    screen.get_by_role_and_label(Role::Button, name).click();
    screen.run();
}

/// Adds a provider of the kind named `title` in the Add menu.
pub(super) fn add_provider(screen: &mut Harness<'static, Screen>, title: &str) {
    screen.get_by_label("Add").click();
    screen.run();
    screen.get_by_role_and_label(Role::Button, title).click();
    screen.run();
}

/// The field of the provider form that takes a model ID to exclude by hand.
pub(super) const EXCLUDE_FIELD: &str = "Model ID to exclude";

/// Excludes the model `x` by ID in the form of the selected provider, so that it has something
/// to save.
pub(super) fn edit_provider(screen: &mut Harness<'static, Screen>) {
    screen
        .get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
        .scroll_to_me();
    screen.run();
    screen
        .get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
        .focus();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
        .type_text("x");
    screen.run_steps(4);
    screen.get_by_label("Exclude model").scroll_to_me();
    screen.run();
    screen.get_by_label("Exclude model").click();
    screen.run_steps(4);
}

/// Types `text` into the API key field of a new provider's Account card.
pub(super) fn type_api_key(screen: &mut Harness<'static, Screen>, text: &str) {
    screen.get_by_role(Role::PasswordInput).scroll_to_me();
    screen.run_steps(4);
    screen.get_by_role(Role::PasswordInput).focus();
    screen.run_steps(4);
    screen.get_by_role(Role::PasswordInput).type_text(text);
    screen.run_steps(4);
}

pub(super) fn type_into_document(screen: &mut Harness<'static, Screen>, text: &str) {
    screen.get_by_role(Role::MultilineTextInput).focus();
    screen.run_steps(4);
    screen.get_by_role(Role::MultilineTextInput).type_text(text);
    screen.run_steps(4);
}

#[test]
fn what_is_saved_and_what_is_applied_are_shown_apart() {
    let screen = loaded('b');
    screen.get_by_label("The saved file is not applied to the running core: it changed outside Model Settings. Save a change or restart the core to apply it.");
    // The way to the model sections is the menu, not a button of this tab.
    for tab in ["Providers", "Routing", "Agent roles"] {
        assert!(screen.query_by_label(tab).is_none(), "{tab}");
    }
    drop(screen);

    let screen = loaded('a');
    screen.get_by_label("Saved settings are applied.");
}

/// Whether a button or text with this label is drawn.
fn shown(screen: &Harness<'static, Screen>, label: &str) -> bool {
    screen.query_all_by_label_contains(label).next().is_some()
}

// Given: saves that apply themselves
// When: the screens are drawn applied, saved-but-behind, and after an apply failed
// Then: no Reload models button exists in any state; Try again is drawn once, in the Model
//       Settings navigation, and only while the apply failed; the Config file tab says where it is
#[test]
fn reload_models_is_gone_and_try_again_is_only_in_model_settings_while_an_apply_failed() {
    for saved in ['a', 'b'] {
        let mut screen = loaded(saved);
        assert!(!shown(&screen, "Reload models") && !shown(&screen, "Try again"));
        for tab in ["Providers", "Routing", "Agent roles"] {
            open_modal(&mut screen, tab);
            assert!(
                !shown(&screen, "Reload models") && !shown(&screen, "Try again"),
                "{tab}"
            );
        }
    }

    let mut screen = failed_apply();
    for tab in ["Providers", "Routing", "Agent roles"] {
        open_modal(&mut screen, tab);
        assert!(!shown(&screen, "Reload models"), "{tab}");
        assert_eq!(screen.query_all_by_label("Try again").count(), 1, "{tab}");
    }
    screen.get_by_label("Close").click();
    screen.run_steps(3);
    assert!(!shown(&screen, "Reload models") && !screen.query_by_label("Try again").is_some());
    assert!(shown(
        &screen,
        "Fix the cause and save again, or press Try again in Model Settings."
    ));
}

/// A reload that failed part-way leaves the models a mixture: the screen says
/// it does not know, and the reason, even when the saved file is the one that
/// was applied before (the hash of a file that was put back equals the old one).
#[test]
fn an_unknown_applied_state_is_shown_with_its_reason_not_as_applied() {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    answer(
        &mut screen,
        first[0].tag,
        snapshot_of('a', None, Some("the project did not load")),
    );
    screen.get_by_label(
        "Applying the saved settings to the running core failed: the project did not load. Fix the cause and save again, or press Try again in Model Settings.",
    );
    assert!(
        screen
            .query_by_label("Saved settings are applied.")
            .is_none()
    );
    assert!(
        screen
            .query_by_label("The saved file is not applied to the running core: it changed outside Model Settings. Save a change or restart the core to apply it.")
            .is_none()
    );
}

#[test]
fn a_save_quotes_the_revision_of_its_draft_and_is_not_sent_twice() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# edited\n");
    screen.get_by_label("Save file").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1, "one click, one command");
    let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]) else {
        panic!("a document save was expected");
    };
    assert_eq!(save.expected_revision, revision('a'));
    assert!(save.text.contains("# edited"), "{:?}", save.text);

    // While it runs, a second save cannot be made and nothing else is sent.
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveDocument,
            OperationState::Pending,
        )),
    );
    screen.get_by_label("Working…");
    assert!(asked(&mut screen).is_empty());
}

#[test]
fn a_refused_save_keeps_the_draft_and_says_why() {
    let reason = "Remote or unverified connections cannot change core.restart.targets. Use a verified local connection on the machine running the core.";
    let other = "issue submission settings require a verified local human";
    let cases = [
        (ErrorCode::StaleRevision, None, STALE_REREAD),
        // The core's own reason is what the screen shows.
        (ErrorCode::PermissionDenied, Some(reason), reason),
        (ErrorCode::PermissionDenied, Some(other), other),
    ];
    for (code, message, expected) in cases {
        let mut screen = loaded('a');
        type_into_document(&mut screen, "# edited\n");
        screen.get_by_label("Save file").click();
        let sent = asked(&mut screen);
        let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]).clone() else {
            panic!("a document save was expected");
        };
        answer(
            &mut screen,
            sent[0].tag,
            command_reply(view(
                &save.operation_id,
                SettingsOperationKind::SaveDocument,
                OperationState::Pending,
            )),
        );
        let mut failed = view(
            &save.operation_id,
            SettingsOperationKind::SaveDocument,
            OperationState::Failed { code },
        );
        failed.message = message.map(str::to_owned);
        screen.state_mut().feature.event(&completed(failed));
        screen.run_steps(4);
        let shown = screen
            .query_all_by_label_contains(expected)
            .next()
            .is_some();
        assert!(shown, "{code:?} says why");
        if message == Some(other) {
            assert!(
                screen
                    .query_all_by_label_contains("core.restart.targets")
                    .next()
                    .is_none(),
                "a refusal on other grounds is not blamed on the restart targets"
            );
        }
        // The edit is still there, and the snapshot is read again.
        let again = asked(&mut screen);
        assert!(again.iter().any(|a| matches!(
            query_of(a),
            Query::Settings(SettingsQuery::GetSettingsSnapshot {})
        )));
        screen.get_by_role(Role::MultilineTextInput);
        // While the file is read again the same save would only be refused again.
        assert_eq!(
            screen
                .get_by_label("Save file")
                .accesskit_node()
                .is_disabled(),
            code == ErrorCode::StaleRevision
        );
    }
}

#[test]
fn a_save_is_applied_by_the_core_and_a_failed_apply_offers_try_again() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# edited\n");
    screen.get_by_label("Save file").click();
    let sent = asked(&mut screen);
    let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]).clone() else {
        panic!("a document save was expected");
    };
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveDocument,
            OperationState::Ready,
        )),
    );
    screen.get_by_label("Saved. The model settings are applied to the running core.");

    // A failed apply is the only time the screen offers a retry.
    let mut screen = failed_apply();
    screen.get_by_label("Try again").click();
    let sent = asked(&mut screen);
    let reload = sent
        .iter()
        .filter(|action| {
            matches!(
                action.request,
                crate::core_client::features::FeatureRequest::Command(_)
            )
        })
        .find_map(|action| match settings_command(action) {
            SettingsCommand::ReloadModels(reload) => Some((action.tag, reload.clone())),
            _ => None,
        })
        .expect("a reload was sent");
    answer(
        &mut screen,
        reload.0,
        command_reply(view(
            &reload.1.operation_id,
            SettingsOperationKind::ReloadModels,
            OperationState::Pending,
        )),
    );
    screen.state_mut().feature.event(&completed(view(
        &reload.1.operation_id,
        SettingsOperationKind::ReloadModels,
        OperationState::Ready,
    )));
    screen.run_steps(4);
    screen.get_by_label(
        "Models reloaded. Requests from now on use them (what was already sent does not change).",
    );
}

#[test]
fn a_lost_reply_or_a_reconnect_asks_for_the_operation_and_does_not_resend() {
    let mut screen = failed_apply();
    screen.get_by_label("Try again").click();
    let sent = asked(&mut screen);
    let SettingsCommand::ReloadModels(reload) = settings_command(&sent[0]).clone() else {
        panic!("a reload was expected");
    };
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    let asked_again = asked(&mut screen);
    assert_eq!(asked_again.len(), 1);
    assert!(matches!(
        query_of(&asked_again[0]),
        Query::Settings(SettingsQuery::GetSettingsOperation { operation_id })
            if *operation_id == reload.operation_id
    ));
    answer(
        &mut screen,
        asked_again[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Operation(view(
            &reload.operation_id,
            SettingsOperationKind::ReloadModels,
            OperationState::Ready,
        ))))),
    );
    screen.get_by_label(
        "Models reloaded. Requests from now on use them (what was already sent does not change).",
    );

    // A running operation survives a new snapshot as a question, not a command.
    let mut screen = failed_apply();
    screen.get_by_label("Try again").click();
    let sent = asked(&mut screen);
    answer(&mut screen, sent[0].tag, ok_command());
    screen.state_mut().feature.reset();
    let after = asked(&mut screen);
    assert!(after.iter().all(|action| matches!(
        action.request,
        crate::core_client::features::FeatureRequest::Query(_)
    )));
}

fn not_found() -> FeatureReply {
    FeatureReply::Query(Err(
        FeatureError::new("the operation is unknown").with_code(ErrorCode::NotFound)
    ))
}

#[test]
fn a_save_whose_end_was_lost_with_a_core_restart_is_unknown_and_keeps_the_draft() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# edited\n");
    screen.get_by_label("Save file").click();
    let sent = asked(&mut screen);
    let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]).clone() else {
        panic!("a document save was expected");
    };
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    screen.get_by_label("Working…");
    // The core restarted: it does not know the operation any more.
    let asked_again = asked(&mut screen);
    let query = asked_again
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Settings(SettingsQuery::GetSettingsOperation { operation_id })
                    if *operation_id == save.operation_id
            )
        })
        .expect("the operation is asked for");
    answer(&mut screen, query.tag, not_found());
    screen.run_steps(4);

    // Not busy for ever, the result said to be unknown, the edit still there
    // and the snapshot read again to show what the file holds.
    assert!(screen.query_by_label("Working…").is_none());
    assert!(
        screen
            .query_all_by_label_contains("The result of the operation could not be confirmed")
            .next()
            .is_some()
    );
    screen.get_by_role(Role::MultilineTextInput);
    let again = asked(&mut screen);
    let snapshot_query = again
        .iter()
        .find(|a| {
            matches!(
                query_of(a),
                Query::Settings(SettingsQuery::GetSettingsSnapshot {})
            )
        })
        .expect("the snapshot is read again");
    // The file moved on (the lost save was written): the draft is not replaced.
    answer(&mut screen, snapshot_query.tag, snapshot('b', 'a'));
    screen.run_steps(4);
    screen.get_by_role(Role::MultilineTextInput);
    assert!(
        !screen
            .get_by_label("Save file")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn text_typed_while_a_save_runs_is_not_discarded_when_the_save_ends() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# first\n");
    screen.get_by_label("Save file").click();
    let sent = asked(&mut screen);
    let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]).clone() else {
        panic!("a document save was expected");
    };
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveDocument,
            OperationState::Pending,
        )),
    );
    // The person keeps typing while the save runs.
    type_into_document(&mut screen, "# second\n");
    let mut done = view(
        &save.operation_id,
        SettingsOperationKind::SaveDocument,
        OperationState::Ready,
    );
    done.revision = Some(revision('b'));
    screen.state_mut().feature.event(&completed(done));
    screen.run_steps(4);
    // What was typed after the sent text is still there, and is the only
    // change left to save, over the revision the save produced.
    screen.get_by_role(Role::MultilineTextInput);
    assert!(
        !screen
            .get_by_label("Save file")
            .accesskit_node()
            .is_disabled()
    );
    let _ = asked(&mut screen);
    screen.get_by_label("Save file").click();
    let next = asked(&mut screen);
    let SettingsCommand::SaveDocument(second) = next
        .iter()
        .filter(|a| {
            matches!(
                a.request,
                crate::core_client::features::FeatureRequest::Command(_)
            )
        })
        .map(settings_command)
        .next()
        .expect("a second save")
        .clone()
    else {
        panic!("a document save was expected");
    };
    assert_eq!(second.expected_revision, revision('b'));
    assert!(second.text.contains("# second"), "{:?}", second.text);
}

#[test]
fn a_pending_reply_arriving_after_the_end_does_not_make_the_screen_busy_again() {
    let mut screen = failed_apply();
    screen.get_by_label("Try again").click();
    let sent = asked(&mut screen);
    let SettingsCommand::ReloadModels(reload) = settings_command(&sent[0]).clone() else {
        panic!("a reload was expected");
    };
    // The end is announced before the answer to the command that started it.
    screen.state_mut().feature.event(&completed(view(
        &reload.operation_id,
        SettingsOperationKind::ReloadModels,
        OperationState::Ready,
    )));
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &reload.operation_id,
            SettingsOperationKind::ReloadModels,
            OperationState::Pending,
        )),
    );
    screen.run_steps(4);
    assert!(screen.query_by_label("Working…").is_none());
    screen.get_by_label(
        "Models reloaded. Requests from now on use them (what was already sent does not change).",
    );
}

pub(super) fn provider_save(action: &crate::core_client::features::FeatureAction) -> SaveProvider {
    let SettingsCommand::SaveProvider(save) = settings_command(action).clone() else {
        panic!("a provider save was expected");
    };
    *save
}

// Given: a screen that has read a provider named `local`
// When: it is edited and saved, the core refuses it with a reason, and the save is made again
// Then: the command quotes the snapshot revision and the profile being replaced, the
//       refusal is shown with its reason and the form keeps what was typed, and the
//       saved provider closes the form
#[test]
fn an_edited_provider_is_saved_with_its_revision_and_the_outcome_is_shown() {
    use workbench_protocol::namespaces::settings::ProviderInput;
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1, "one click, one command");
    let save = provider_save(&sent[0]);
    assert_eq!(save.expected_revision, revision('a'));
    assert_eq!(save.original_name.as_deref(), Some("local"));
    let ProviderInput::OpenaiCompatible {
        name,
        base_url,
        credential,
        default_model,
        ..
    } = &save.provider
    else {
        panic!("an OpenAI-compatible provider was expected");
    };
    assert_eq!(
        (name.as_str(), base_url.as_str(), default_model.as_str()),
        ("local", "https://llm.example.invalid/v1", "m")
    );
    assert_eq!(credential, &CredentialRef::Env { var: "KEY".into() });

    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            OperationState::Pending,
        )),
    );
    screen.get_by_label("Working…");
    let mut refused = view(
        &save.operation_id,
        SettingsOperationKind::SaveProvider,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest,
        },
    );
    refused.message = Some("base_url is not a URL".into());
    screen.state_mut().feature.event(&completed(refused));
    screen.run_steps(4);
    assert!(
        screen
            .query_all_by_label_contains("base_url is not a URL")
            .next()
            .is_some(),
        "the refusal says why"
    );
    // What was typed is still there, and the snapshot is read again; nothing is resent.
    let again = asked(&mut screen);
    assert!(again.iter().all(|a| matches!(
        query_of(a),
        Query::Settings(SettingsQuery::GetSettingsSnapshot {})
    )));
    answer(&mut screen, again[0].tag, snapshot('a', 'a'));
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    let save = provider_save(&sent[0]);
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            OperationState::Pending,
        )),
    );
    screen
        .state_mut()
        .feature
        .event(&completed(saved_provider_view(&save)));
    screen.run_steps(2);
    answer_with_written_snapshot(&mut screen);
    screen.run_steps(4);
    screen.get_by_label("Provider settings saved and applied to the running core.");
    assert!(
        screen.get_by_label("Save").accesskit_node().is_disabled(),
        "the saved provider is open again as saved, with nothing to save"
    );
}

/// The end of a provider save, which wrote revision `b`.
fn saved_provider_view(save: &SaveProvider) -> SettingsOperationView {
    let mut ready = view(
        &save.operation_id,
        SettingsOperationKind::SaveProvider,
        OperationState::Ready,
    );
    ready.revision = Some(revision('b'));
    ready
}

/// Answers the one read of the snapshot with revision `b`, in which `local` excludes `x` (what
/// `edit_provider` typed).
fn answer_with_written_snapshot(screen: &mut Harness<'static, Screen>) {
    let read = settings_asked(screen);
    assert_eq!(read.len(), 1, "the snapshot is read again once");
    answer_read_with(screen, &read[0], 'b', "x");
}

/// Answers the read of the snapshot `read` with revision `saved`, in which `local` excludes
/// `excluded`.
fn answer_read_with(
    screen: &mut Harness<'static, Screen>,
    read: &crate::core_client::features::FeatureAction,
    saved: char,
    excluded: &str,
) {
    let mut written = provider("local");
    written.excluded_models = vec![excluded.into()];
    answer_provider_read(screen, read, saved, written);
}

fn answer_provider_read(
    screen: &mut Harness<'static, Screen>,
    read: &crate::core_client::features::FeatureAction,
    saved: char,
    written: ProviderView,
) {
    assert!(matches!(
        query_of(read),
        Query::Settings(SettingsQuery::GetSettingsSnapshot {})
    ));
    answer(
        screen,
        read.tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
            SettingsSnapshot {
                include_notices: Vec::new(),
                resident_sessions: None,
                revision: revision(saved),
                applied_revision: Some(revision('a')),
                apply_failure: None,
                document: DOCUMENT.into(),
                providers: vec![written],
                problem: None,
                provider_templates: provider_templates(),
            },
        ))))),
    );
}

/// Edits the selected provider and saves it; returns once the core reported the save as
/// written (revision `b`), with the snapshot still the one from before it.
fn save_edited_provider(screen: &mut Harness<'static, Screen>) {
    edit_provider(screen);
    screen.get_by_label("Save").click();
    let sent = asked(screen);
    let save = provider_save(&sent[0]);
    answer(
        screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            OperationState::Pending,
        )),
    );
    screen
        .state_mut()
        .feature
        .event(&completed(saved_provider_view(&save)));
    screen.run_steps(4);
}

/// The names of the models the open form excludes, one per line.
fn excluded_models_shown(screen: &Harness<'static, Screen>) -> Option<String> {
    screen.get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD);
    let names: Vec<String> = screen
        .query_all_by_label_contains("Stop excluding ")
        .filter_map(|node| node.accesskit_node().label())
        .map(|label| label.trim_start_matches("Stop excluding ").to_owned())
        .collect();
    Some(names.join("\n"))
}

// Given: a provider edited and saved, whose end reaches the screen before the snapshot that
//        holds the write (the snapshot it still has is the one from before the save)
// When: the new snapshot arrives
// Then: the form shows what was saved, not what the old snapshot had, and has nothing to save
#[test]
fn a_saved_provider_keeps_what_was_saved_until_and_after_the_new_snapshot() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    let save = provider_save(&sent[0]);
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            OperationState::Pending,
        )),
    );
    screen
        .state_mut()
        .feature
        .event(&completed(saved_provider_view(&save)));
    screen.run_steps(4);
    // Until the new snapshot is read the form still shows what was saved.
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));

    answer_with_written_snapshot(&mut screen);
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    assert!(
        screen.get_by_label("Save").accesskit_node().is_disabled(),
        "what is shown is what the core has"
    );
}

// Given: a saved provider waiting for the snapshot that holds the write
// When: what is shown is looked at before that snapshot is in
// Then: the form cannot be changed (typing, Save and Discard), so nothing typed can be lost
#[test]
fn a_saved_provider_is_read_only_until_the_new_snapshot_is_in() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    save_edited_provider(&mut screen);
    let disabled = |screen: &Harness<'static, Screen>, role, label: &str| {
        screen
            .get_by_role_and_label(role, label)
            .accesskit_node()
            .is_disabled()
    };
    assert!(disabled(&screen, Role::TextInput, EXCLUDE_FIELD));
    assert!(disabled(&screen, Role::Button, "Save"));
    assert!(disabled(&screen, Role::Button, "Discard"));
    assert!(
        !screen.get_by_label("Close").accesskit_node().is_disabled(),
        "only the form waits, not the modal"
    );

    answer_with_written_snapshot(&mut screen);
    screen.run_steps(4);
    assert!(!disabled(&screen, Role::TextInput, EXCLUDE_FIELD));
}

// Given: a provider saved (written as `b`), and another client's change on top of it (`c`)
// When: the read after the save finds `c`, never `b`
// Then: the form shows `c`, the newest, and has nothing to save
#[test]
fn a_saved_provider_follows_a_snapshot_that_skipped_the_written_revision() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    save_edited_provider(&mut screen);
    let read = settings_asked(&mut screen);
    assert_eq!(read.len(), 1, "the snapshot is read again once");
    answer_read_with(&mut screen, &read[0], 'c', "y");
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("y"));
    assert!(
        screen.get_by_label("Save").accesskit_node().is_disabled(),
        "what is shown is what the core has"
    );
}

// Given: a snapshot read asked before the save ended, and the save that then ended
// When: that early read is answered with the snapshot from before the save
// Then: it is not taken for the one that holds the write; the read asked after the save is
#[test]
fn a_late_snapshot_read_asked_before_the_save_ended_is_not_the_one_that_holds_the_write() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    let save = provider_save(&sent[0]);
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            OperationState::Pending,
        )),
    );
    // Another client's change makes the screen read the snapshot while its own save runs.
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
            revision: revision('b'),
            applied_revision: Some(revision('a')),
        }));
    let early = settings_asked(&mut screen);
    assert_eq!(early.len(), 1);
    screen
        .state_mut()
        .feature
        .event(&completed(saved_provider_view(&save)));
    screen.run_steps(4);

    answer_read_with(&mut screen, &early[0], 'a', "");
    screen.run_steps(4);
    assert_eq!(
        excluded_models_shown(&screen).as_deref(),
        Some("x"),
        "the form still shows what was saved"
    );
    assert!(
        screen
            .get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
            .accesskit_node()
            .is_disabled(),
        "and still waits for the read asked after the save"
    );
    answer_with_written_snapshot(&mut screen);
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    assert!(screen.get_by_label("Save").accesskit_node().is_disabled());
}

// Given: a provider saved, and the modal closed and opened again before the new snapshot is in
// When: the snapshot held is still the one from before the save
// Then: no form is made from it; the new snapshot opens the provider as it was saved
#[test]
fn reopening_the_modal_before_the_new_snapshot_does_not_open_the_provider_from_the_old_one() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    save_edited_provider(&mut screen);
    let read = settings_asked(&mut screen);
    assert_eq!(read.len(), 1, "the snapshot is read again once");
    screen.get_by_label("Close").click();
    screen.run();
    assert!(
        screen
            .state_mut()
            .feature
            .as_settings_mut()
            .expect("the settings feature")
            .modal_tab()
            .is_none(),
        "waiting for the snapshot does not keep the modal open, nor ask to discard"
    );
    open_modal(&mut screen, "Providers");
    assert!(
        screen
            .query_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
            .is_none(),
        "nothing is opened from the snapshot of before the save"
    );

    answer_read_with(&mut screen, &read[0], 'b', "x");
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    assert!(
        screen.get_by_label("Save").accesskit_node().is_disabled(),
        "what is shown is what the core has"
    );
}

// Given: a provider saved, whose first read of the snapshot afterwards fails
// When: the modal is closed and opened again before the read is retried and succeeds
// Then: the provider is not opened from the snapshot of before the save in between
#[test]
fn a_failed_read_after_the_save_does_not_let_a_reopened_modal_open_the_old_snapshot() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    save_edited_provider(&mut screen);
    let read = settings_asked(&mut screen);
    assert_eq!(read.len(), 1, "the snapshot is read again once");
    answer(
        &mut screen,
        read[0].tag,
        FeatureReply::Query(Err(FeatureError::new("the core is not reachable"))),
    );
    screen.get_by_label("Retry reading settings").click();
    screen.run_steps(2);
    let retry = settings_asked(&mut screen);
    assert_eq!(retry.len(), 1, "the failed read is asked for again");
    screen.get_by_label("Close").click();
    screen.run();
    open_modal(&mut screen, "Providers");
    assert!(
        screen
            .query_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
            .is_none(),
        "nothing is opened from the snapshot of before the save"
    );

    answer_read_with(&mut screen, &retry[0], 'b', "x");
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
}

// Given: a new OpenAI-compatible form, which starts without a base URL
// When: it is saved
// Then: nothing is sent and the missing field is named; the key is typed into the form, not
//       left for after the save
#[test]
fn a_new_provider_form_names_what_is_missing_and_sends_nothing() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    add_provider(&mut screen, "Custom");
    assert!(
        screen
            .query_all_by_label_contains("Save to add an API key")
            .next()
            .is_none()
    );
    assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 1);
    screen.get_by_label("Save").click();
    assert!(asked(&mut screen).is_empty());
    screen.run_steps(2);
    screen.get_by_label("Enter a base URL.");
}

// Given: a saved provider whose key is read from an environment variable
// When: Stored is chosen
// Then: the keyring account, which a save needs and which is empty, is on screen without
//       opening Advanced
#[test]
fn choosing_stored_for_an_env_var_provider_shows_the_empty_account_unfolded() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    select_provider(&mut screen, "local");
    screen.get_by_role_and_label(Role::Button, "Stored").click();
    screen.run();
    screen.get_by_role_and_label(Role::TextInput, "Keyring service");
    let account = screen.get_by_role_and_label(Role::TextInput, "Keyring account");
    assert_eq!(account.value().unwrap_or_default(), "");
}

// Given: a new provider, whose keyring service and account are filled in
// When: its Advanced fold is hovered, opened, edited and closed
// Then: the fold starts closed and says both values, opening shows them for editing, and
//       closing keeps what was typed
#[test]
fn the_keyring_advanced_fold_starts_closed_and_keeps_what_is_typed() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    add_provider(&mut screen, "Custom");
    assert!(screen.query_by_label("Keyring account").is_none());
    screen.get_by_label("Advanced").hover();
    screen.run_steps(4);
    screen.get_by_label_contains("Keyring service: evorch · account: ");

    screen.get_by_label("Advanced").click();
    screen.run_steps(4);
    let account = screen.get_by_role_and_label(Role::TextInput, "Keyring account");
    account.focus();
    screen.run_steps(2);
    screen
        .get_by_role_and_label(Role::TextInput, "Keyring account")
        .type_text("-2");
    screen.run_steps(2);
    screen.get_by_label("Advanced").click();
    screen.run_steps(4);
    assert!(screen.query_by_label("Keyring account").is_none());
    screen.get_by_label("Advanced").click();
    screen.run_steps(4);
    let value = screen
        .get_by_role_and_label(Role::TextInput, "Keyring account")
        .value()
        .unwrap_or_default();
    assert!(value.ends_with("-2"), "{value}");
}

// Given: a provider form opened at revision `a`
// When: the file changes to `b` before it is saved, and then the form is saved as it is,
//       and then opened again on the newest content and saved
// Then: the first save quotes `a` (the core refuses it as stale, so the other client's
//       change is not overwritten), the screen says the file moved and offers a re-read,
//       and only the explicit re-read makes the next save quote `b`
#[test]
fn a_provider_form_saves_against_the_revision_it_was_opened_from() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    // Another client changes the file; this screen reads the new snapshot.
    screen.state_mut().feature.reset();
    let read = settings_asked(&mut screen);
    assert_eq!(read.len(), 1);
    answer(&mut screen, read[0].tag, snapshot('b', 'b'));
    screen.run_steps(2);
    screen.get_by_label("Reopen with the latest settings");
    assert!(
        screen
            .query_all_by_label_contains("saving will be refused")
            .next()
            .is_some()
    );

    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let save = provider_save(&sent[0]);
    assert_eq!(
        save.expected_revision,
        revision('a'),
        "the revision the form was opened from, not the newest"
    );
    let mut stale = view(
        &save.operation_id,
        SettingsOperationKind::SaveProvider,
        OperationState::Failed {
            code: ErrorCode::StaleRevision,
        },
    );
    stale.message = Some("the settings changed since this revision".into());
    screen.state_mut().feature.event(&completed(stale));
    screen.run_steps(4);
    screen.get_by_label("Save");
    assert!(
        screen
            .query_all_by_label_contains("Reopen with the latest settings")
            .next()
            .is_some(),
        "the form stays, with the way to re-read"
    );
    let _ = asked(&mut screen);

    screen
        .get_by_label("Reopen with the latest settings")
        .scroll_to_me();
    screen.run();
    screen
        .get_by_label("Reopen with the latest settings")
        .click();
    screen.run_steps(4);
    assert!(
        screen
            .query_all_by_label_contains("Reopen with the latest settings")
            .next()
            .is_none()
    );
    edit_provider(&mut screen);
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    assert_eq!(provider_save(&sent[0]).expected_revision, revision('b'));
}

// Given: a provider save that is running
// When: it ends, another provider is added, and the end is seen again
// Then: the form opened since stays open, and nothing can be added while the save runs
#[test]
fn a_finished_save_does_not_close_a_form_it_was_not_made_from() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    let save = provider_save(&sent[0]);
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            OperationState::Pending,
        )),
    );
    // While the save runs the list, Add and Discard wait for it.
    assert!(
        screen
            .get_by_label("Discard")
            .accesskit_node()
            .is_disabled()
    );
    let ready = completed(saved_provider_view(&save));
    screen.state_mut().feature.event(&ready);
    screen.run_steps(2);
    answer_with_written_snapshot(&mut screen);
    screen.run_steps(2);
    add_provider(&mut screen, "Custom");
    assert!(screen.query_all_by_label("openai-compat").next().is_some());
    // The end of the earlier save, seen again, does not close the form opened since.
    screen.state_mut().feature.event(&ready);
    screen.run_steps(2);
    assert!(screen.query_all_by_label("openai-compat").next().is_some());
}

/// The screen is told the settings changed and reads revision `revision`, with `providers`
/// (and `problem` when the file could not be read).
fn read_snapshot(
    screen: &mut Harness<'static, Screen>,
    revision_char: char,
    providers: Vec<ProviderView>,
    problem: Option<SettingsProblem>,
) {
    read_snapshot_noticing(screen, revision_char, providers, problem, Vec::new());
}

fn read_snapshot_noticing(
    screen: &mut Harness<'static, Screen>,
    revision_char: char,
    providers: Vec<ProviderView>,
    problem: Option<SettingsProblem>,
    include_notices: Vec<String>,
) {
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
            revision: revision(revision_char),
            applied_revision: Some(revision(revision_char)),
        }));
    screen.run_steps(2);
    let read = settings_asked(screen);
    assert_eq!(read.len(), 1);
    answer(
        screen,
        read[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
            SettingsSnapshot {
                include_notices,
                resident_sessions: None,
                revision: revision(revision_char),
                applied_revision: Some(revision(revision_char)),
                apply_failure: None,
                document: DOCUMENT.into(),
                providers,
                problem,
                provider_templates: provider_templates(),
            },
        ))))),
    );
    screen.run_steps(4);
}

/// Another client deletes `local`: this screen reads revision `b`, without any provider.
fn read_snapshot_without_providers(screen: &mut Harness<'static, Screen>) {
    read_snapshot(screen, 'b', vec![], None);
}

fn says_deleted(screen: &Harness<'static, Screen>) -> bool {
    screen
        .query_all_by_label_contains("deleted elsewhere")
        .next()
        .is_some()
}

// Given: a provider form with unsaved edits
// When: another client deletes that provider and the screen reads the new snapshot
// Then: the edits stay with a note that the provider is gone, saving over it is not offered,
//       and Discard drops them
#[test]
fn edits_of_a_provider_deleted_elsewhere_are_kept_until_discarded() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    read_snapshot_without_providers(&mut screen);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    assert!(
        screen
            .query_all_by_label_contains("deleted elsewhere")
            .next()
            .is_some()
    );
    assert!(screen.get_by_label("Save").accesskit_node().is_disabled());
    screen.get_by_label("Save").click();
    screen.run_steps(2);
    assert!(
        settings_asked(&mut screen).is_empty(),
        "nothing is saved over the missing provider"
    );
    // Further snapshots do not drop it either.
    read_snapshot_without_providers(&mut screen);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));

    screen.get_by_label("Discard").click();
    screen.run_steps(4);
    assert!(
        screen
            .query_all_by_label_contains("deleted elsewhere")
            .next()
            .is_none()
    );
    assert!(screen.query_all_by_label(EXCLUDE_FIELD).next().is_none());
}

// Given: a native Claude plan with a quota used rule and Show quota off, edited in its form
// When: another client deletes it, and the edits are kept as a new provider and saved
// Then: the new plan is a Claude plan on agent-sdk: the quota used field is off with the reason,
//       there is no note that the quota is still fetched, the typed rule is dropped and the edit
//       stays, and the save adds a provider that sends no rule
#[test]
fn edits_kept_as_a_new_claude_plan_follow_what_the_new_plan_can_judge() {
    use workbench_protocol::namespaces::settings::ProviderInput;
    const PERCENT: &str = "Stop new runs at quota used";
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(mut snapshot)))) =
        snapshot('a', 'a')
    else {
        unreachable!()
    };
    let mut plan = provider("plan");
    plan.kind = ProviderKind::AnthropicSubscription;
    plan.base_url = "https://api.anthropic.com".into();
    plan.credential = CredentialRef::Keyring {
        service: "evorch".into(),
        account: "plan".into(),
    };
    plan.quota_supported = true;
    plan.stop_at_quota_used_percent = Some(70);
    snapshot.providers = vec![plan];
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(snapshot)))),
    );
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    select_provider(&mut screen, "plan");
    let percent = |screen: &Harness<'static, Screen>| {
        screen
            .get_by_role_and_label(Role::TextInput, PERCENT)
            .accesskit_node()
            .is_disabled()
    };
    assert!(!percent(&screen), "a native plan judges its rule");
    edit_provider(&mut screen);
    read_snapshot_without_providers(&mut screen);
    screen.get_by_label("Keep as a new provider").scroll_to_me();
    screen.run();
    screen.get_by_label("Keep as a new provider").click();
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    assert!(percent(&screen), "a new Claude plan is on agent-sdk");
    screen.get_by_label_contains("agent-sdk backend");
    assert!(
        screen
            .query_all_by_label_contains("Quota is still fetched")
            .next()
            .is_none()
    );
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    let save = provider_save(&sent[0]);
    assert_eq!(save.original_name, None);
    let ProviderInput::Subscription {
        stop_at_quota_used_percent,
        excluded_models,
        ..
    } = save.provider
    else {
        panic!("a Claude plan was expected");
    };
    assert_eq!(stop_at_quota_used_percent, None);
    assert_eq!(excluded_models, vec!["x".to_owned()]);
}

// Given: a provider form with unsaved edits whose provider was deleted elsewhere
// When: the edits are kept as a new provider and saved
// Then: the save adds a provider (no profile is replaced) against the newest revision
#[test]
fn edits_of_a_deleted_provider_can_be_saved_as_a_new_provider() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    read_snapshot_without_providers(&mut screen);
    screen.get_by_label("Keep as a new provider").scroll_to_me();
    screen.run();
    screen.get_by_label("Keep as a new provider").click();
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let save = provider_save(&sent[0]);
    assert_eq!(save.original_name, None);
    assert_eq!(save.provider.name(), "local");
    assert_eq!(save.expected_revision, revision('b'));
}

// Given: a provider form without edits
// When: another client deletes that provider
// Then: the form is dropped as before; there is nothing to keep
#[test]
fn an_unedited_form_of_a_provider_deleted_elsewhere_is_dropped() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    read_snapshot_without_providers(&mut screen);
    assert!(
        screen
            .query_all_by_label_contains("deleted elsewhere")
            .next()
            .is_none()
    );
    assert!(screen.query_all_by_label(EXCLUDE_FIELD).next().is_none());
}

// Given: edits of a provider that another client deleted
// When: a provider of the same name is created again
// Then: the edits are still those of the deleted one: nothing reopens or replaces them, and only
//       Discard (or keeping them as a new provider) ends them
#[test]
fn a_provider_created_again_under_the_same_name_is_not_the_one_the_edits_were_made_on() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    read_snapshot_without_providers(&mut screen);
    read_snapshot(&mut screen, 'c', vec![provider("local")], None);
    assert!(says_deleted(&screen));
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    assert!(
        screen
            .query_all_by_label_contains("Reopen with the latest settings")
            .next()
            .is_none(),
        "the form cannot be replaced by the newer provider"
    );
    assert!(screen.get_by_label("Save").accesskit_node().is_disabled());
    assert!(
        !screen
            .get_by_label("Discard")
            .accesskit_node()
            .is_disabled()
    );

    screen.get_by_label("Discard").click();
    screen.run_steps(4);
    assert!(!says_deleted(&screen));
    assert_eq!(
        excluded_models_shown(&screen).as_deref(),
        Some(""),
        "the provider created again is opened as it is"
    );
}

// Given: edits of a deleted provider, and a provider of the same name created again
// When: the edits are kept as a new provider and saved
// Then: nothing is sent (it would replace the provider created again), the form stays with a
//       reason, and under another name it is saved as a new provider
#[test]
fn a_new_provider_is_not_saved_over_one_of_the_same_name() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    read_snapshot_without_providers(&mut screen);
    read_snapshot(&mut screen, 'c', vec![provider("local")], None);
    screen.get_by_label("Keep as a new provider").scroll_to_me();
    screen.run();
    screen.get_by_label("Keep as a new provider").click();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    screen.run_steps(4);
    assert!(
        asked(&mut screen).is_empty(),
        "a save without an original name would replace the provider of that name"
    );
    assert!(
        screen
            .query_all_by_label_contains("already exists")
            .next()
            .is_some()
    );
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));

    let name = screen.get_by_role_and_label(Role::TextInput, "Name");
    name.focus();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::TextInput, "Name")
        .type_text("-2");
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let save = provider_save(&sent[0]);
    assert_eq!(save.original_name, None);
    assert_eq!(save.provider.name(), "local-2");
}

// Given: a provider form with unsaved edits
// When: the settings are read again but the file could not be read, so the list is empty
// Then: that is not a deletion: the form stays as it was, with no note and no way to turn it into
//       a new provider; and a form already marked as deleted cannot be turned into one either
#[test]
fn a_list_that_did_not_load_is_not_a_deletion() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    read_snapshot(
        &mut screen,
        'b',
        vec![],
        Some(SettingsProblem::InvalidConfig),
    );
    assert!(!says_deleted(&screen));
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    // The file reads again and has the provider: the edits are still there to save or discard.
    read_snapshot(&mut screen, 'c', vec![provider("local")], None);
    assert!(!says_deleted(&screen));
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));

    // Deleted for sure, then the file cannot be read.
    read_snapshot(&mut screen, 'd', vec![], None);
    assert!(says_deleted(&screen));
    read_snapshot(&mut screen, 'e', vec![], Some(SettingsProblem::Unreadable));
    assert!(says_deleted(&screen));
    screen.get_by_label("Keep as a new provider").scroll_to_me();
    screen.run();
    assert!(
        screen
            .get_by_label("Keep as a new provider")
            .accesskit_node()
            .is_disabled()
    );
}

// Given: an existing draft and a snapshot with a newer revision but no trustworthy list
// Then: no operation can send a command or replace it, but it can still be discarded
#[test]
fn an_unavailable_provider_list_does_not_look_empty_or_allow_reopening() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    read_snapshot(
        &mut screen,
        'b',
        vec![],
        Some(SettingsProblem::InvalidConfig),
    );
    screen.get_by_label_contains("Provider list unavailable");
    assert!(screen.query_by_label("0 PROVIDERS").is_none());
    for label in [
        "Save",
        "Add",
        "Reopen with the latest settings",
        "Fetch models",
    ] {
        assert!(
            screen.get_by_label(label).accesskit_node().is_disabled(),
            "{label}"
        );
    }
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    assert!(settings_asked(&mut screen).is_empty());
    assert!(
        !screen
            .get_by_label("Discard")
            .accesskit_node()
            .is_disabled()
    );
    screen.get_by_label("Discard").click();
    screen.run_steps(4);
    assert!(
        screen
            .query_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
            .is_none()
    );
}

// Given: a Fetch from the original provider, whose reply arrives after that provider is deleted
// Then: the fetch cannot follow the draft through recreation, Keep as new or a subsequent save
#[test]
fn a_fetch_result_cannot_follow_a_deleted_draft_to_another_provider() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    edit_provider(&mut screen);
    let fetch = start_fetch(&mut screen);
    screen.state_mut().feature.event(&completed(view(
        &fetch.operation_id,
        SettingsOperationKind::FetchProviderModels,
        OperationState::Ready,
    )));
    let read = settings_asked(&mut screen);
    let read = read
        .iter()
        .find(|a| {
            matches!(
                query_of_or_none(a),
                Some(Query::Settings(SettingsQuery::GetProviderModels { .. }))
            )
        })
        .expect("fetch result was requested")
        .tag;
    read_snapshot_without_providers(&mut screen);
    read_snapshot(&mut screen, 'c', vec![provider("local")], None);
    answer(
        &mut screen,
        read,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
            candidates(&fetch.operation_id, &["old-candidate"], false),
        )))),
    );
    assert!(
        screen
            .get_by_label("Fetch models")
            .accesskit_node()
            .is_disabled()
    );
    assert!(screen.query_by_label("old-candidate").is_none());

    // Keep the orphan, remove the recreated profile, then save the draft under its original name.
    screen.get_by_label("Keep as a new provider").scroll_to_me();
    screen.run();
    screen.get_by_label("Keep as a new provider").click();
    screen.run_steps(4);
    read_snapshot(&mut screen, 'd', vec![], None);
    // A stale new draft can only save once explicitly reopened against the readable list.
    assert!(screen.get_by_label("Save").accesskit_node().is_disabled());
    screen
        .get_by_label("Reopen with the latest settings")
        .scroll_to_me();
    screen.run();
    screen
        .get_by_label("Reopen with the latest settings")
        .click();
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    screen.get_by_label("Save").click();
    let request = settings_asked(&mut screen);
    let save = provider_save(&request[0]);
    assert_eq!(save.original_name, None);
    assert_eq!(save.expected_revision, revision('d'));
    let mut ready = saved_provider_view(&save);
    ready.revision = Some(revision('e'));
    screen.state_mut().feature.event(&completed(ready));
    let read = settings_asked(&mut screen);
    answer_read_with(&mut screen, &read[0], 'e', "x");
    assert!(
        !screen
            .get_by_label("Fetch models")
            .accesskit_node()
            .is_disabled()
    );
    assert!(screen.query_by_label("old-candidate").is_none());
    assert!(screen.query_by_label_contains("Fetched").is_none());
}

// Given: unsaved edits, whether of a deleted provider or of one that is still there
// When: the connection is lost (the snapshot is dropped) and the modal is asked to close
// Then: closing asks first instead of dropping the edits
#[test]
fn closing_while_reconnecting_asks_before_dropping_edits() {
    for deleted in [true, false] {
        let mut screen = loaded('a');
        open_modal(&mut screen, "Providers");
        edit_provider(&mut screen);
        if deleted {
            read_snapshot_without_providers(&mut screen);
        }
        screen.state_mut().feature.reset();
        let _ = asked(&mut screen);
        let feature = screen
            .state_mut()
            .feature
            .as_settings_mut()
            .expect("the settings feature");
        feature.request_close();
        assert!(feature.confirm_close, "deleted: {deleted}");
        assert!(feature.form.is_some(), "deleted: {deleted}");
    }
}

// Given: a reload whose reply was lost
// When: asking for its operation fails with an error other than not-found
// Then: the screen is not left busy, and the error is shown
#[test]
fn an_operation_that_cannot_be_asked_for_does_not_keep_the_screen_busy() {
    let mut screen = failed_apply();
    screen.get_by_label("Try again").click();
    let sent = asked(&mut screen);
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    let check = asked(&mut screen);
    assert!(matches!(
        query_of(&check[0]),
        Query::Settings(SettingsQuery::GetSettingsOperation { .. })
    ));
    answer(
        &mut screen,
        check[0].tag,
        FeatureReply::Query(Err(FeatureError::new("the send queue is full"))),
    );
    screen.run_steps(4);
    assert!(screen.query_by_label("Working…").is_none());
    assert!(
        !screen
            .get_by_label("Try again")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        screen
            .query_all_by_label_contains("the send queue is full")
            .next()
            .is_some()
    );
}

// Given: a save that is running and no settings modal
// When: the footer menu asks for the Routing tab
// Then: the modal opens on it
#[test]
fn the_footer_opens_the_modal_while_an_operation_runs() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# edited\n");
    screen.get_by_label("Save file").click();
    let sent = asked(&mut screen);
    let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]) else {
        panic!("a document save was expected");
    };
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveDocument,
            OperationState::Pending,
        )),
    );
    screen.get_by_label("Working…");
    let feature = screen.state_mut().feature.as_settings_mut().unwrap();
    feature.open_modal(SettingsTab::Routing);
    assert_eq!(feature.modal_tab(), Some(SettingsTab::Routing));
}

pub(in crate::core_client::features) fn feature_view(
    revision: char,
    web_tools: bool,
) -> FeatureReply {
    use workbench_protocol::namespaces::settings::{
        BrowserFeature, FeatureSettingsView, FeatureValues, PullRequestFeature,
        ThreadCleanupFeature,
    };
    let values = FeatureValues {
        pull_requests: PullRequestFeature {
            enabled: false,
            auto_fix_enabled: false,
            include_in_review: true,
            pending_poll_seconds: 30,
            stable_poll_seconds: 300,
            timeout_seconds: 30,
        },
        agent_web_tools: web_tools,
        sandbox_escalation: Default::default(),
        browser: BrowserFeature {
            enabled: true,
            executable: None,
            max_pages: 8,
            max_tabs: 4,
            coordinate_actions: false,
        },
        thread_cleanup: ThreadCleanupFeature {
            auto_archive_after_days: 0,
            closed_lane_archive_after_days: 1,
            archived_delete_after_days: 0,
        },
        self_improvement: workbench_protocol::namespaces::settings::SelfImprovementFeature {
            enabled: false,
            boundary_learning: false,
            max_candidates: 200,
            daily_limit: 20,
        },
        issue_reporting:
            workbench_protocol::namespaces::improvement::submission::ReportingMode::Confirm,
        idle_compaction: workbench_protocol::namespaces::settings::IdleCompactionFeature {
            enabled: false,
            threshold_percent: 40,
            compaction_enabled: true,
            providers: vec![],
        },
        web_access: workbench_protocol::namespaces::settings::WebAccessFeature {
            enabled: false,
            port: 7878,
            allowed_hosts: Some(Vec::new()),
            allowed_hosts_count: 0,
            allowed_origins_count: 0,
        },
        run_js: run_js_saved(false, &["worker:wide", "worker:focused"]),
    };
    FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::FeatureSettings(
        Box::new(FeatureSettingsView {
            revision: revision_of(revision),
            saved: values.clone(),
            running: values,
            restart_pending: vec![],
            idle_defaults: vec![],
            problem: None,
            web_access: None,
            run_js: run_js_options(true),
        }),
    ))))
}

/// The saved `[tools.run_js]` as the view carries it (the scopes within the bound).
pub(in crate::core_client::features) fn run_js_saved(
    enabled: bool,
    scopes: &[&str],
) -> workbench_protocol::namespaces::settings::RunJsFeature {
    workbench_protocol::namespaces::settings::RunJsFeature {
        enabled,
        scopes: Some(scopes.iter().map(|scope| (*scope).to_owned()).collect()),
        scopes_count: u32::try_from(scopes.len()).unwrap(),
    }
}

/// What the core offers run_js to: the capable roles with their listed categories.
pub(in crate::core_client::features) fn run_js_options(
    available: bool,
) -> workbench_protocol::namespaces::settings::RunJsOptions {
    use workbench_protocol::namespaces::settings::{RunJsOptions, RunJsRoleOption};
    let role = |role: &str, categories: &[&str]| RunJsRoleOption {
        role: role.into(),
        categories: categories.iter().map(|c| (*c).to_owned()).collect(),
    };
    RunJsOptions {
        available,
        roles: vec![
            role(
                "worker",
                &[
                    "quick",
                    "wide",
                    "focused",
                    "module-fix",
                    "visual",
                    "writing",
                    "research",
                ],
            ),
            role("reviewer", &["plan-review"]),
            role("explorer", &[]),
            role("web_researcher", &[]),
            role("planner", &[]),
            role("advisor", &["requirements", "optimization"]),
        ],
    }
}

fn revision_of(c: char) -> SettingsRevision {
    revision(c)
}

/// A screen with the Features modal open over a view saved at revision `a`.
fn features_loaded() -> Harness<'static, Screen> {
    let mut screen = loaded('a');
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
        .open_features();
    let asked = asked(&mut screen);
    let query = asked
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Settings(SettingsQuery::GetFeatureSettings {})
            )
        })
        .expect("the feature view is read when the modal opens");
    answer(&mut screen, query.tag, feature_view('a', true));
    screen.run_steps(8);
    screen
}

// Given: a snapshot that carries notices about the included files
// When: the Config file tab is drawn, and again after a snapshot without them
// Then: the notices are shown apart from any problem, and are gone with the next snapshot
#[test]
fn include_notices_are_shown_and_cleared() {
    let mut screen = loaded('a');
    let notice = "Add include = [\"config.d/*.toml\"] at the top of config.toml to read the 2 file(s) in config.d that are not read (a.toml, b.toml).";
    read_snapshot_noticing(&mut screen, 'b', vec![], None, vec![notice.into()]);
    assert!(
        screen
            .query_all_by_label_contains("that are not read")
            .next()
            .is_some()
    );
    read_snapshot(&mut screen, 'c', vec![], None);
    assert!(
        screen
            .query_all_by_label_contains("that are not read")
            .next()
            .is_none()
    );
}

// Given: the Config file tab / When: it is drawn
// Then: it has no session-only web tools switch (the persistent one is in Features)
#[test]
fn the_config_file_tab_has_no_session_only_web_tools_switch() {
    let screen = loaded('a');
    for label in ["Enable web tools", "Disable web tools", "Agent web tools"] {
        assert!(screen.query_by_label(label).is_none(), "{label}");
    }
}

/// A Features view with a Web access card that names one origin in the Config file.
fn features_with_origins() -> Harness<'static, Screen> {
    let mut screen = loaded('a');
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
        .open_features();
    let asked = asked(&mut screen);
    let query = asked
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Settings(SettingsQuery::GetFeatureSettings {})
            )
        })
        .expect("the feature view is read when the modal opens");
    let mut reply = feature_view('a', true);
    if let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::FeatureSettings(view)))) =
        &mut reply
    {
        view.saved.web_access.enabled = true;
        view.running.web_access.enabled = true;
        view.saved.web_access.allowed_origins_count = 1;
        view.running.web_access.allowed_origins_count = 1;
    }
    answer(&mut screen, query.tag, reply);
    screen.run_steps(8);
    screen
}

/// A Features modal over the view `edit` changed (saved and running alike).
fn features_with(
    edit: impl FnOnce(&mut workbench_protocol::namespaces::settings::FeatureSettingsView),
) -> Harness<'static, Screen> {
    let mut screen = loaded('a');
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
        .open_features();
    let asked = asked(&mut screen);
    let query = asked
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Settings(SettingsQuery::GetFeatureSettings {})
            )
        })
        .expect("the feature view is read when the modal opens");
    let mut reply = feature_view('a', true);
    if let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::FeatureSettings(view)))) =
        &mut reply
    {
        edit(view);
    }
    answer(&mut screen, query.tag, reply);
    screen.run_steps(8);
    screen
}

const RUN_JS: &str = "run_js (experimental)";

fn switch_run_js(screen: &mut Harness<'static, Screen>) {
    let switch = screen.get_by_role_and_label(Role::CheckBox, RUN_JS);
    switch.scroll_to_me();
    screen.run_steps(4);
    screen.get_by_role_and_label(Role::CheckBox, RUN_JS).click();
    screen.run_steps(4);
}

fn open_offered_to(screen: &mut Harness<'static, Screen>) {
    screen.get_by_label("Offered to").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Offered to").click();
    screen.run_steps(4);
}

fn ticked(screen: &Harness<'static, Screen>, name: &str) -> bool {
    screen
        .get_by_role_and_label(Role::CheckBox, name)
        .accesskit_node()
        .toggled()
        == Some(egui::accesskit::Toggled::True)
}

fn disabled(screen: &Harness<'static, Screen>, name: &str) -> bool {
    screen
        .get_by_role_and_label(Role::CheckBox, name)
        .accesskit_node()
        .is_disabled()
}

fn saved_feature_save(
    screen: &mut Harness<'static, Screen>,
) -> workbench_protocol::namespaces::settings::SaveFeatureSettings {
    screen.get_by_label("Save").click();
    let sent = asked(screen);
    assert_eq!(sent.len(), 1, "one Save, one command");
    let SettingsCommand::SaveFeatureSettings(save) = settings_command(&sent[0]).clone() else {
        panic!("a feature save was expected");
    };
    save
}

// Given: the Features modal on a core that runs run_js, saved off with the default scopes
// When: it opens
// Then: the card sits between Agent web tools and Agent browser, "Offered to" is closed and
//       summarises the scopes, and the list is not drawn
#[test]
fn the_run_js_card_sits_after_web_tools_and_starts_closed_with_a_summary() {
    let screen = features_loaded();
    let y = |label: &str| {
        screen
            .get_by_role_and_label(Role::CheckBox, label)
            .rect()
            .min
            .y
    };
    assert!(y("Agent web tools") < y(RUN_JS) && y(RUN_JS) < y("Agent browser"));
    screen.get_by_label("About run_js (experimental)");
    screen.get_by_label("Offered to");
    screen.get_by_label("Worker: wide, focused");
    assert!(
        screen
            .query_by_role_and_label(Role::CheckBox, "Worker: wide")
            .is_none()
    );
}

// Given: run_js saved off
// When: it is switched on, "Reviewer: plan-review" is ticked in the opened list and Save is pressed
// Then: one command quotes revision a, names run_js only, and sends the switch and the saved
//       scopes with the new one after them
#[test]
fn saving_run_js_sends_the_switch_and_the_saved_scopes_with_the_new_tick() {
    let mut screen = features_loaded();
    switch_run_js(&mut screen);
    open_offered_to(&mut screen);
    screen
        .get_by_role_and_label(Role::CheckBox, "Reviewer: plan-review")
        .click();
    screen.run_steps(4);

    let save = saved_feature_save(&mut screen);

    assert_eq!(save.expected_revision, revision('a'));
    assert_eq!(
        save.changes.run_js,
        Some(workbench_protocol::namespaces::settings::RunJsPatch {
            enabled: Some(true),
            scopes: Some(vec![
                "worker:wide".into(),
                "worker:focused".into(),
                "reviewer:plan-review".into()
            ]),
        })
    );
    assert!(save.changes.pull_requests.is_none() && save.changes.agent_web_tools.is_none());
    assert!(save.changes.browser.is_none() && save.changes.web_access.is_none());
}

// Given: run_js on with Worker's wide and focused saved
// When: a whole role is ticked, then every listed tick is removed, and the list is closed again
// Then: a ticked role covers its categories (shown on, not editable), an empty list warns even
//       while closed, and the switch being off leaves the list read only
#[test]
fn a_whole_role_covers_its_categories_and_an_empty_list_warns() {
    let mut screen = features_with(|view| {
        view.saved.run_js.enabled = true;
        view.running.run_js.enabled = true;
    });
    open_offered_to(&mut screen);
    screen
        .get_by_role_and_label(Role::CheckBox, "Worker")
        .click();
    screen.run_steps(4);
    assert!(ticked(&screen, "Worker: quick") && disabled(&screen, "Worker: quick"));

    screen
        .get_by_role_and_label(Role::CheckBox, "Worker")
        .click();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::CheckBox, "Worker: wide")
        .click();
    screen
        .get_by_role_and_label(Role::CheckBox, "Worker: focused")
        .click();
    screen.run_steps(4);
    screen.get_by_label_contains("No role is selected in this list.");
    screen.get_by_label("Offered to").click();
    screen.run_steps(4);
    screen.get_by_label_contains("No role is selected in this list.");
    screen.get_by_label("None");
}

// Given: run_js on with only a scope the screen does not list
// When: the modal opens
// Then: the list reads as nothing selected (the warning shows, the summary counts the entry in
//       the Config file), and with the switch off the categories cannot be edited
#[test]
fn only_unlisted_scopes_warn_and_a_switched_off_list_is_read_only() {
    let screen = features_with(|view| {
        for values in [&mut view.saved, &mut view.running] {
            values.run_js = run_js_saved(true, &["worker:conversation"]);
        }
    });
    screen.get_by_label_contains("No role is selected in this list.");
    screen.get_by_label("+1 in Config file");

    let mut screen = features_loaded();
    open_offered_to(&mut screen);
    assert!(disabled(&screen, "Worker: wide"));
    assert!(ticked(&screen, "Worker: wide"));
}

// Given: a core that never runs run_js (Windows) and the switch saved on in the file
// When: the modal opens, the list is opened, and Open Config file is pressed
// Then: the card says only "Not available on Windows" (badge, reason, hover and ⓘ), the switch is
//       off and disabled, the note and the way to the Config file show, the saved scopes read as
//       disabled ticks, nothing can be saved, and the way leads to the Config file
#[test]
fn run_js_on_windows_is_read_only_and_says_only_that_it_is_not_available() {
    let mut screen = features_with(|view| {
        view.run_js = run_js_options(false);
        for values in [&mut view.saved, &mut view.running] {
            values.run_js = run_js_saved(true, &["worker:wide", "worker:focused"]);
        }
    });
    screen.get_by_label_contains("Unavailable on Windows");
    screen.get_by_label("Not available on Windows");
    assert_eq!(
        screen
            .get_by_label("About run_js (experimental)")
            .accesskit_node()
            .description(),
        Some("Not available on Windows".to_owned())
    );
    let switch = screen.get_by_role_and_label(Role::CheckBox, RUN_JS);
    assert_eq!(
        switch.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::False)
    );
    assert!(switch.accesskit_node().is_disabled());
    screen.get_by_label("On in Config file, but ignored on Windows.");
    screen.get_by_label("Worker: wide, focused");
    assert!(screen.get_by_label("Save").accesskit_node().is_disabled());

    open_offered_to(&mut screen);
    assert!(ticked(&screen, "Worker: wide") && disabled(&screen, "Worker: wide"));
    assert!(!ticked(&screen, "Worker: quick") && disabled(&screen, "Worker: quick"));
    assert!(
        screen
            .query_by_label_contains("No role is selected")
            .is_none()
    );

    screen.get_by_label("Open Config file").click();
    screen.run_steps(4);
    assert!(matches!(
        screen.state().frame.settings.as_slice(),
        [SettingsIntent::ConfigFile]
    ));
}

// Given: a core that never runs run_js and the switch saved off
// When: the modal opens
// Then: there is no note about the Config file
#[test]
fn run_js_on_windows_has_no_note_when_the_file_has_it_off() {
    let screen = features_with(|view| view.run_js = run_js_options(false));
    screen.get_by_label("Not available on Windows");
    assert!(
        screen
            .query_by_label_contains("ignored on Windows")
            .is_none()
    );
}

// Given: more scopes in the file than a view carries
// When: the modal opens, the list is opened, and the switch is saved
// Then: the count and the way to the Config file stand in for the list, and the save names the
//       switch only
#[test]
fn run_js_scopes_over_the_wire_bound_are_counted_and_never_sent() {
    let mut screen = features_with(|view| {
        for values in [&mut view.saved, &mut view.running] {
            values.run_js.scopes = None;
            values.run_js.scopes_count = 1025;
        }
    });
    screen.get_by_label("1025 scopes in Config file");
    open_offered_to(&mut screen);
    screen.get_by_label("1025 scopes in Config file");
    screen.get_by_label("Open Config file").click();
    screen.run_steps(4);
    assert!(matches!(
        screen.state().frame.settings.as_slice(),
        [SettingsIntent::ConfigFile]
    ));

    let mut screen = features_with(|view| {
        for values in [&mut view.saved, &mut view.running] {
            values.run_js.scopes = None;
            values.run_js.scopes_count = 1025;
        }
    });
    switch_run_js(&mut screen);
    let save = saved_feature_save(&mut screen);
    assert_eq!(
        save.changes.run_js,
        Some(workbench_protocol::namespaces::settings::RunJsPatch {
            enabled: Some(true),
            scopes: None
        })
    );
}

fn full_run_js_view(view: &mut workbench_protocol::namespaces::settings::FeatureSettingsView) {
    let mut scopes = vec!["worker:conversation"; 1023];
    scopes.push("worker:wide");
    for values in [&mut view.saved, &mut view.running] {
        values.run_js = run_js_saved(true, &scopes);
    }
}

// Given: 1,024 saved scopes (1,023 the screen does not list and Worker's wide), the most a view
//        may carry
// When: the list is opened, a tick is removed and another is added, and Save is pressed
// Then: while full, an addition is disabled (with the reason) but the removal, the switch and
//       the other sections are not; after the removal the addition is allowed and the save
//       keeps every unlisted entry, stays within the bound, and passes the wire check
#[test]
fn a_full_list_stops_additions_only_and_a_removal_makes_room() {
    let mut screen = features_with(full_run_js_view);
    open_offered_to(&mut screen);
    assert!(disabled(&screen, "Worker: focused") && disabled(&screen, "Reviewer"));
    assert!(!disabled(&screen, "Worker: wide"));
    assert!(
        !screen
            .get_by_role_and_label(Role::CheckBox, RUN_JS)
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        !screen
            .get_by_role_and_label(Role::CheckBox, "Agent web tools")
            .accesskit_node()
            .is_disabled()
    );
    screen
        .get_by_role_and_label(Role::CheckBox, "Worker: focused")
        .hover();
    screen.run_steps(6);
    screen.get_by_label("Too many scopes in Config file. Uncheck one first.");

    screen
        .get_by_role_and_label(Role::CheckBox, "Worker: wide")
        .click();
    screen.run_steps(4);
    assert!(!disabled(&screen, "Worker: focused"));
    screen
        .get_by_role_and_label(Role::CheckBox, "Worker: focused")
        .click();
    screen.run_steps(4);

    let save = saved_feature_save(&mut screen);
    let scopes = save.changes.run_js.clone().unwrap().scopes.unwrap();
    assert_eq!(scopes.len(), 1024);
    assert_eq!(
        scopes
            .iter()
            .filter(|s| *s == "worker:conversation")
            .count(),
        1023
    );
    assert_eq!(scopes.last().map(String::as_str), Some("worker:focused"));
    assert!(save.changes.validate().is_ok());
}

// Given: the same full list
// When: only the switch is changed and saved
// Then: no scopes are sent, so the list the file holds is not rewritten
#[test]
fn a_switch_alone_on_a_full_list_sends_no_scopes() {
    let mut screen = features_with(full_run_js_view);
    switch_run_js(&mut screen);
    let save = saved_feature_save(&mut screen);
    assert_eq!(
        save.changes.run_js,
        Some(workbench_protocol::namespaces::settings::RunJsPatch {
            enabled: Some(false),
            scopes: None
        })
    );
}

// Given: unsaved edits in Features and the Open Config file of the Web access card pressed
// When: "Keep editing" is chosen, and then Open Config file and "Discard and close"
// Then: keeping the edit goes nowhere and keeps the draft; discarding closes Features and goes to
//       the Config file
#[test]
fn open_config_file_over_unsaved_edits_asks_and_goes_there_only_once_discarded() {
    let mut screen = features_with_origins();
    screen
        .get_by_role_and_label(Role::CheckBox, "Agent web tools")
        .click();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::CheckBox, "Web access")
        .scroll_to_me();
    screen.run_steps(6);

    screen.get_by_label("Open Config file").click();
    screen.run_steps(4);
    screen.get_by_label("Discard and close");
    assert!(screen.state().frame.settings.is_empty(), "nothing yet");

    screen.get_by_label("Keep editing").click();
    screen.run_steps(4);
    screen.get_by_label_contains("1 unsaved change");
    assert!(screen.state().frame.settings.is_empty(), "editing goes on");

    screen.get_by_label("Open Config file").click();
    screen.run_steps(4);
    screen.get_by_label("Discard and close").click();
    screen.run_steps(4);
    assert!(screen.query_by_label("Discard and close").is_none());
    assert!(
        !screen
            .state()
            .feature
            .as_settings()
            .unwrap()
            .features_open()
    );
    assert!(matches!(
        screen.state().frame.settings.as_slice(),
        [SettingsIntent::ConfigFile]
    ));
}

// Given: the question asked by Open Config file
// When: the close button of Features answers it, and the close is asked again and discarded
// Then: the earlier wish to go to the Config file is gone: nothing opens it
#[test]
fn a_discard_question_asked_by_the_close_does_not_inherit_the_config_file() {
    let mut screen = features_with_origins();
    screen
        .get_by_role_and_label(Role::CheckBox, "Agent web tools")
        .click();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::CheckBox, "Web access")
        .scroll_to_me();
    screen.run_steps(6);
    screen.get_by_label("Open Config file").click();
    screen.run_steps(4);
    screen.get_by_label("Close").click();
    screen.run_steps(4);
    assert!(screen.query_by_label("Discard and close").is_none());
    screen.get_by_label("Close").click();
    screen.run_steps(4);
    screen.get_by_label("Discard and close").click();
    screen.run_steps(4);
    assert!(screen.state().frame.settings.is_empty());
}

// Given: the Features modal on a view saved at `a`
// When: Agent web tools is switched off and saved, and the core refuses
// Then: exactly one command quotes `a` with only the web tools section, the refusal is
//       shown, the draft is kept, and the same save can be sent again as a new operation
#[test]
fn a_refused_feature_save_keeps_the_draft_and_can_be_sent_again() {
    let mut screen = features_loaded();
    screen
        .get_by_role_and_label(Role::CheckBox, "Agent web tools")
        .click();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let SettingsCommand::SaveFeatureSettings(first) = settings_command(&sent[0]) else {
        panic!("a feature save was expected");
    };
    assert_eq!(first.expected_revision, revision('a'));
    assert_eq!(first.changes.agent_web_tools, Some(false));
    assert!(first.changes.pull_requests.is_none());
    assert!(first.changes.browser.is_none());
    assert!(first.changes.thread_cleanup.is_none());
    let first_id = first.operation_id.clone();

    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::new("permission denied"))),
    );
    screen.run_steps(4);
    assert!(screen.query_all_by_label("permission denied").count() >= 1);
    screen.get_by_label("Save").click();
    let again: Vec<_> = asked(&mut screen)
        .into_iter()
        .filter(|action| {
            matches!(
                action.request,
                crate::core_client::features::FeatureRequest::Command(_)
            )
        })
        .collect();
    assert_eq!(again.len(), 1);
    let SettingsCommand::SaveFeatureSettings(second) = settings_command(&again[0]) else {
        panic!("a feature save was expected");
    };
    assert_ne!(second.operation_id, first_id);
    assert_eq!(second.changes.agent_web_tools, Some(false));
}

// Given: a feature save in flight
// When: the screen is pressed to Save again before the core answers
// Then: nothing more is sent
#[test]
fn a_feature_save_in_flight_is_not_sent_twice() {
    let mut screen = features_loaded();
    screen
        .get_by_role_and_label(Role::CheckBox, "Agent web tools")
        .click();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    assert_eq!(asked(&mut screen).len(), 1);
    screen.run_steps(4);
    assert!(asked(&mut screen).is_empty());
}

fn fetch_command(
    action: &crate::core_client::features::FeatureAction,
) -> workbench_protocol::namespaces::settings::FetchProviderModels {
    let SettingsCommand::FetchProviderModels(fetch) = settings_command(action).clone() else {
        panic!("a model fetch was expected");
    };
    fetch
}

fn candidates(
    id: &OperationId,
    models: &[&str],
    truncated: bool,
) -> workbench_protocol::namespaces::settings::ProviderModelCandidates {
    workbench_protocol::namespaces::settings::ProviderModelCandidates {
        operation_id: id.clone(),
        provider: "local".into(),
        models: models.iter().map(|id| (*id).to_owned()).collect(),
        truncated,
        details: Vec::new(),
        account: None,
    }
}

/// Clicks Fetch models and answers the command as the core does: pending.
fn start_fetch(
    screen: &mut Harness<'static, Screen>,
) -> workbench_protocol::namespaces::settings::FetchProviderModels {
    screen.get_by_label("Fetch models").scroll_to_me();
    screen.run();
    screen.get_by_label("Fetch models").click();
    let sent = settings_asked(screen);
    assert_eq!(sent.len(), 1, "one click, one command");
    let fetch = fetch_command(&sent[0]);
    answer(
        screen,
        sent[0].tag,
        command_reply(view(
            &fetch.operation_id,
            SettingsOperationKind::FetchProviderModels,
            OperationState::Pending,
        )),
    );
    fetch
}

// Given: a saved provider open in Providers
// When: Fetch models is pressed, the operation ends and its result is read
// Then: the command names the saved provider and the revision only, the panel lists what was
//       found (a filter narrows it), a picked id is added to the form, and nothing is saved
#[test]
fn fetching_models_names_the_provider_lists_the_result_and_adds_picked_ids_to_the_form() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    let fetch = start_fetch(&mut screen);
    assert_eq!(fetch.provider, "local");
    assert_eq!(fetch.expected_revision, revision('a'));
    screen.get_by_label_contains("Fetching models");

    screen.state_mut().feature.event(&completed(view(
        &fetch.operation_id,
        SettingsOperationKind::FetchProviderModels,
        OperationState::Ready,
    )));
    let read = settings_asked(&mut screen);
    let read: Vec<_> = read
        .iter()
        .filter(|a| {
            matches!(
                query_of(a),
                Query::Settings(SettingsQuery::GetProviderModels { .. })
            )
        })
        .collect();
    assert_eq!(read.len(), 1, "the result is read once");
    let Query::Settings(SettingsQuery::GetProviderModels { operation_id }) = query_of(read[0])
    else {
        unreachable!()
    };
    assert_eq!(operation_id, &fetch.operation_id);
    answer(
        &mut screen,
        read[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
            candidates(&fetch.operation_id, &["alpha", "beta", "m"], true),
        )))),
    );
    screen.get_by_label_contains("3 available");
    screen.get_by_label_contains("offers more models");
    screen.get_by_label("alpha");
    screen.get_by_label("beta");
    screen.get_by_label_contains("Added");

    screen.get_by_label("alpha").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("alpha").click();
    screen.run_steps(2);
    screen.get_by_label("Add selected (1)").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Add selected (1)").click();
    screen.run_steps(4);
    screen.get_by_label("Enable alpha");
    assert!(
        settings_asked(&mut screen).iter().all(|a| !matches!(
            &a.request,
            crate::core_client::features::FeatureRequest::Command(_)
        )),
        "picking models saves nothing"
    );
    screen.get_by_label("Save").click();
    let save = provider_save(&settings_asked(&mut screen)[0]);
    let workbench_protocol::namespaces::settings::ProviderInput::OpenaiCompatible {
        models, ..
    } = &save.provider
    else {
        panic!("an OpenAI-compatible provider was expected");
    };
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["m", "alpha"]
    );
}

// Given: a fetched model candidate is selected
// When: the same id is entered manually in the provider form
// Then: it is not counted as a remaining candidate or added a second time
#[test]
fn manually_adding_a_picked_candidate_removes_it_from_the_selected_count() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    let fetch = start_fetch(&mut screen);
    screen.state_mut().feature.event(&completed(view(
        &fetch.operation_id,
        SettingsOperationKind::FetchProviderModels,
        OperationState::Ready,
    )));
    let read = settings_asked(&mut screen);
    let read = read
        .iter()
        .find(|a| {
            matches!(
                query_of_or_none(a),
                Some(Query::Settings(SettingsQuery::GetProviderModels { .. }))
            )
        })
        .expect("the fetched result is read");
    answer(
        &mut screen,
        read.tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
            candidates(&fetch.operation_id, &["alpha"], false),
        )))),
    );
    screen.get_by_label("alpha").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("alpha").click();
    screen.run_steps(2);
    screen.get_by_label("Add selected (1)");

    screen
        .get_by_role_and_label(Role::TextInput, "Model ID to add")
        .focus();
    screen.run_steps(2);
    screen
        .get_by_role_and_label(Role::TextInput, "Model ID to add")
        .type_text("alpha");
    screen.run_steps(2);
    screen.get_by_label("Add model").click();
    screen.run_steps(4);

    let add_selected = screen.get_by_label("Add selected (0)");
    assert!(
        add_selected.accesskit_node().is_disabled(),
        "the manually added id is no longer a candidate to add"
    );
    screen.get_by_label("Save").click();
    let sent = settings_asked(&mut screen);
    let save = provider_save(&sent[0]);
    let workbench_protocol::namespaces::settings::ProviderInput::OpenaiCompatible {
        models, ..
    } = &save.provider
    else {
        panic!("an OpenAI-compatible provider was expected");
    };
    assert_eq!(
        models.iter().filter(|model| model.id == "alpha").count(),
        1,
        "the manually entered candidate is persisted only once"
    );

    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            OperationState::Pending,
        )),
    );
    screen.run_steps(4);
    screen
        .state_mut()
        .feature
        .event(&completed(saved_provider_view(&save)));
    screen.run_steps(4);

    let read = settings_asked(&mut screen);
    let mut written = provider("local");
    written.models.push(ModelView {
        id: "alpha".into(),
        ..written.models[0].clone()
    });
    answer_provider_read(&mut screen, &read[0], 'b', written);
    screen.run_steps(4);
    assert!(
        screen
            .get_by_label("Add selected (0)")
            .accesskit_node()
            .is_disabled(),
        "the already-saved model stays out of the selected candidate count after the snapshot"
    );
}

/// What a fetch found with the catalog's names: `(id, display name)`, a `None` name for an id
/// the catalog does not name.
fn named_candidates(
    id: &OperationId,
    models: &[(&str, Option<&str>)],
) -> workbench_protocol::namespaces::settings::ProviderModelCandidates {
    use workbench_protocol::namespaces::settings::provider_models::{
        CapabilityState, ModelCapabilities,
    };
    let ids: Vec<&str> = models.iter().map(|(id, _)| *id).collect();
    let mut found = candidates(id, &ids, false);
    found.details = models
        .iter()
        .map(|(id, name)| ModelCapabilities {
            id: (*id).to_owned(),
            display_name: name.map(str::to_owned),
            reasoning_efforts: Vec::new(),
            default_reasoning_effort: None,
            fast: CapabilityState::Unknown,
            ultrafast: CapabilityState::Unknown,
            daybreak_blue: CapabilityState::Unknown,
            daybreak_red: CapabilityState::Unknown,
        })
        .collect();
    found
}

/// Ends the fetch `fetch` and answers the read of its result with `found`.
fn finish_fetch(
    screen: &mut Harness<'static, Screen>,
    fetch: &workbench_protocol::namespaces::settings::FetchProviderModels,
    found: workbench_protocol::namespaces::settings::ProviderModelCandidates,
) {
    screen.state_mut().feature.event(&completed(view(
        &fetch.operation_id,
        SettingsOperationKind::FetchProviderModels,
        OperationState::Ready,
    )));
    let read = settings_asked(screen);
    let read = read
        .iter()
        .find(|a| {
            matches!(
                query_of_or_none(a),
                Some(Query::Settings(SettingsQuery::GetProviderModels { .. }))
            )
        })
        .expect("the fetched result is read");
    answer(
        screen,
        read.tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
            found,
        )))),
    );
    screen.run_steps(4);
}

/// Saves the frame to `EVORCH_CORE_CLIENT_CAPTURE` for a person to look at, when it is set,
/// with the theme installed so that the icons are drawn.
fn capture_themed(screen: &mut Harness<'static, Screen>, name: &str) {
    if std::env::var_os("EVORCH_CORE_CLIENT_CAPTURE").is_none() {
        return;
    }
    crate::theme::install(&screen.ctx);
    screen.run_steps(4);
    crate::core_client::features::execution::tests::capture(screen, name);
}

// Given: a saved provider whose models were not fetched
// When: the excluded models offer Fetch models, it is pressed and the list arrives
// Then: a model is picked from the list by its display name, shown by that name, can be brought
//       back, and the save sends its ID; nothing is typed
#[test]
fn excluded_models_are_picked_by_name_from_the_fetched_list() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    screen.get_by_label("No model list yet.");
    capture_themed(&mut screen, "excluded-models-not-fetched");
    let fetch_button = screen.get_by_label("Fetch models to choose from");
    assert!(!fetch_button.accesskit_node().is_disabled());
    fetch_button.click();
    let sent = settings_asked(&mut screen);
    assert_eq!(sent.len(), 1, "one click, one command");
    let fetch = fetch_command(&sent[0]);
    assert_eq!(fetch.provider, "local");
    assert_eq!(fetch.expected_revision, revision('a'));
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &fetch.operation_id,
            SettingsOperationKind::FetchProviderModels,
            OperationState::Pending,
        )),
    );
    finish_fetch(
        &mut screen,
        &fetch,
        named_candidates(
            &fetch.operation_id,
            &[("alpha-2", Some("Alpha Large")), ("beta", None)],
        ),
    );
    assert!(screen.query_by_label("No model list yet.").is_none());

    let pick = |screen: &mut Harness<'static, Screen>, name: &str| {
        screen.get_by_label("Model to exclude").scroll_to_me();
        screen.run();
        screen.get_by_label("Model to exclude").click();
        screen.run();
        capture_themed(screen, "excluded-models-list");
        screen.get_by_label(name).click();
        screen.run_steps(4);
    };
    pick(&mut screen, "Alpha Large");
    assert_eq!(
        excluded_models_shown(&screen).as_deref(),
        Some("Alpha Large")
    );
    screen.get_by_label("EXCLUDED MODELS (1)");
    capture_themed(&mut screen, "excluded-models-picked");

    screen.get_by_label("Stop excluding Alpha Large").click();
    screen.run_steps(4);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some(""));

    pick(&mut screen, "Alpha Large");
    screen.get_by_label("Save").click();
    let save = provider_save(&settings_asked(&mut screen)[0]);
    let workbench_protocol::namespaces::settings::ProviderInput::OpenaiCompatible {
        excluded_models,
        ..
    } = &save.provider
    else {
        panic!("an OpenAI-compatible provider was expected");
    };
    assert_eq!(
        excluded_models,
        &["alpha-2"],
        "the ID is saved, not the name"
    );
}

// Given: a fetch of a saved provider that found no models
// When: the excluded models are shown
// Then: the picker says the provider listed none, rather than that every model is excluded
#[test]
fn an_empty_fetched_list_is_not_called_all_excluded() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    let fetch = start_fetch(&mut screen);
    finish_fetch(
        &mut screen,
        &fetch,
        candidates(&fetch.operation_id, &[], false),
    );
    let picker = screen.get_by_label("Model to exclude");
    assert!(picker.accesskit_node().is_disabled());
    assert_eq!(
        picker.accesskit_node().value().as_deref(),
        Some("The provider listed no models"),
        "not that every model is excluded"
    );
}

// Given: a saved provider with a model ID typed into the excluded field but not added
// When: Save is pressed
// Then: nothing is sent, the ID stays typed and the field says how to add it; once added, the
//       save sends it
#[test]
fn a_typed_excluded_id_is_not_dropped_by_a_save() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    screen
        .get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
        .scroll_to_me();
    screen.run();
    screen
        .get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
        .focus();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
        .type_text("y");
    screen.run_steps(4);

    screen.get_by_label("Save").click();
    screen.run_steps(4);
    assert!(
        settings_asked(&mut screen).iter().all(|a| !matches!(
            &a.request,
            crate::core_client::features::FeatureRequest::Command(_)
        )),
        "nothing is saved while the ID is only typed"
    );
    screen.get_by_label(super::provider_form::EXCLUDE_PENDING);
    assert_eq!(
        screen
            .get_by_role_and_label(Role::TextInput, EXCLUDE_FIELD)
            .value()
            .as_deref(),
        Some("y"),
        "the typed ID is kept"
    );
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some(""));

    screen.get_by_label("Exclude model").click();
    screen.run_steps(4);
    assert!(
        screen
            .query_by_label(super::provider_form::EXCLUDE_PENDING)
            .is_none()
    );
    screen.get_by_label("Save").click();
    let save = provider_save(&settings_asked(&mut screen)[0]);
    let workbench_protocol::namespaces::settings::ProviderInput::OpenaiCompatible {
        excluded_models,
        ..
    } = &save.provider
    else {
        panic!("an OpenAI-compatible provider was expected");
    };
    assert_eq!(excluded_models, &["y"]);
}

// Given: a new provider (not saved, so its models cannot be fetched) and a Codex provider
// When: their forms are shown
// Then: the new one offers Fetch models disabled and still takes an ID by hand; Codex, which has
//       no excluded models, shows none of it
#[test]
fn an_unsaved_provider_cannot_fetch_for_its_excluded_models_but_takes_an_id() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(960.0, 600.0));
    open_modal(&mut screen, "Providers");
    add_provider(&mut screen, "Kimi");
    assert!(
        screen
            .get_by_label("Fetch models to choose from")
            .accesskit_node()
            .is_disabled()
    );
    edit_provider(&mut screen);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    // The same ID is not excluded twice.
    edit_provider(&mut screen);
    assert_eq!(excluded_models_shown(&screen).as_deref(), Some("x"));
    capture_themed(&mut screen, "excluded-models-new-minimum-window");

    screen.get_by_label("Discard").click();
    screen.run_steps(4);
    add_provider(&mut screen, "Codex");
    assert!(screen.query_by_label(EXCLUDE_FIELD).is_none());
    assert!(
        screen
            .query_by_label("Fetch models to choose from")
            .is_none()
    );
}

#[test]
fn an_unsupported_kind_and_a_failed_fetch_leave_manual_entry_and_say_why() {
    for (state, message, shown) in [
        (
            OperationState::Failed {
                code: ErrorCode::UnsupportedCapability,
            },
            None,
            "does not list its models",
        ),
        (
            OperationState::Failed {
                code: ErrorCode::Internal,
            },
            Some("the provider answered HTTP 401"),
            "the provider answered HTTP 401",
        ),
    ] {
        let mut screen = loaded('a');
        open_modal(&mut screen, "Providers");
        let fetch = start_fetch(&mut screen);
        let mut ended = view(
            &fetch.operation_id,
            SettingsOperationKind::FetchProviderModels,
            state,
        );
        ended.message = message.map(str::to_owned);
        screen.state_mut().feature.event(&completed(ended));
        screen.run_steps(4);
        screen.get_by_label_contains(shown);
        screen.get_by_label("Add model");
        assert!(
            settings_asked(&mut screen).iter().all(|a| !matches!(
                query_of_or_none(a),
                Some(Query::Settings(SettingsQuery::GetProviderModels { .. }))
            )),
            "a failed fetch has no result to read"
        );
    }
}

fn query_of_or_none(action: &crate::core_client::features::FeatureAction) -> Option<&Query> {
    match &action.request {
        crate::core_client::features::FeatureRequest::Query(query) => Some(query),
        crate::core_client::features::FeatureRequest::Command(_) => None,
    }
}

// Given: a running fetch
// When: a reconnect resets the screen
// Then: the panel says to fetch again instead of waiting for a result nobody will read
#[test]
fn a_reconnect_ends_a_running_fetch_with_a_message() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    let _ = start_fetch(&mut screen);
    screen.state_mut().feature.reset();
    let again = settings_asked(&mut screen);
    let snapshot_tag = again
        .iter()
        .find(|a| {
            matches!(
                query_of_or_none(a),
                Some(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
            )
        })
        .expect("the snapshot is read again")
        .tag;
    answer(&mut screen, snapshot_tag, snapshot('a', 'a'));
    screen.get_by_label_contains("Fetch again");
}

// Given: the Context window of a model typed as `400k`
// When: the provider is saved
// Then: the override is 400000 tokens; a value that is not a number sends nothing
#[test]
fn a_context_window_override_is_saved_as_tokens_and_a_bad_one_is_refused_in_the_form() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    screen.get_by_label("Context window of m").focus();
    screen.run_steps(4);
    screen.get_by_label("Context window of m").type_text("lots");
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    screen.run_steps(2);
    assert!(settings_asked(&mut screen).is_empty(), "nothing is sent");
    screen.get_by_label_contains("must be a number");
}

// Given: models picked from a fetch result and a provider save that is running
// When: the save is pending
// Then: the candidates cannot be added (the form is opened again from the snapshot of the save,
//       and what was added meanwhile would be lost). The result stays hidden until that snapshot,
//       then the same connection gets the filtered result back without another fetch.
#[test]
fn candidates_are_not_added_while_the_provider_is_being_saved() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    let fetch = start_fetch(&mut screen);
    screen.state_mut().feature.event(&completed(view(
        &fetch.operation_id,
        SettingsOperationKind::FetchProviderModels,
        OperationState::Ready,
    )));
    let read = settings_asked(&mut screen);
    let read = read
        .iter()
        .find(|a| {
            matches!(
                query_of_or_none(a),
                Some(Query::Settings(SettingsQuery::GetProviderModels { .. }))
            )
        })
        .expect("the result is read");
    answer(
        &mut screen,
        read.tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
            candidates(&fetch.operation_id, &["alpha", "beta"], false),
        )))),
    );
    screen.get_by_label("alpha").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("alpha").click();
    screen.run_steps(2);
    screen.get_by_label("Add selected (1)").click();
    screen.run_steps(4);
    screen.get_by_label("Filter fetched models").focus();
    screen.run_steps(2);
    screen.get_by_label("Filter fetched models").type_text("a");
    screen.run_steps(2);
    screen.get_by_label("beta").click();
    screen.run_steps(2);
    edit_provider(&mut screen);
    screen.get_by_label("Add selected (1)").scroll_to_me();
    screen.run_steps(4);
    assert!(
        !screen
            .get_by_label("Add selected (1)")
            .accesskit_node()
            .is_disabled(),
        "nothing is running"
    );

    screen.get_by_label("Save").click();
    let sent = settings_asked(&mut screen);
    let save = provider_save(&sent[0]);
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveProvider,
            OperationState::Pending,
        )),
    );
    screen.run_steps(4);
    assert!(
        screen
            .get_by_label("Add selected (1)")
            .accesskit_node()
            .is_disabled(),
        "the save is running"
    );
    screen
        .state_mut()
        .feature
        .event(&completed(saved_provider_view(&save)));
    screen.run_steps(4);
    assert!(
        screen.query_by_label("Add selected (1)").is_none(),
        "the result must stay hidden while the write is settling"
    );

    // The saved connection is unchanged, only its models and exclusions changed.
    let workbench_protocol::namespaces::settings::ProviderInput::OpenaiCompatible {
        models, ..
    } = &save.provider
    else {
        panic!("expected the existing provider to be saved");
    };
    assert!(models.iter().any(|model| model.id == "alpha"));
    let read = settings_asked(&mut screen);
    let mut written = provider("local");
    written.excluded_models.push("x".into());
    written.models.push(ModelView {
        id: "alpha".into(),
        ..written.models[0].clone()
    });
    answer_provider_read(&mut screen, &read[0], 'b', written);
    assert_eq!(
        screen
            .get_by_label("Filter fetched models")
            .value()
            .as_deref(),
        Some("a")
    );
    assert!(
        screen
            .get_by_role_and_label(Role::CheckBox, "alpha")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        !screen
            .get_by_label("Add selected (1)")
            .accesskit_node()
            .is_disabled()
    );
    screen.get_by_label("Add selected (1)").click();
    screen.run_steps(4);
    assert!(
        screen
            .get_by_role_and_label(Role::CheckBox, "beta")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        settings_asked(&mut screen).is_empty(),
        "the remaining candidate needs no refetch"
    );
}

mod account {
    use super::*;
    use crate::core_client::features::{FeatureAction, FeatureRequest, FeatureView};
    use workbench_protocol::handshake::Capability;
    use workbench_protocol::namespaces::auth::{
        AuthCommand, AuthEvent, AuthOperationKind, AuthOperationView, AuthQuery, AuthReply,
        AuthResult, AuthStatus, CredentialFingerprint, CredentialSlot, CredentialState,
        LoginMethod,
    };
    use workbench_protocol::namespaces::settings::{
        AccountCapabilities, CapabilityState, FetchProviderModels, ProviderModelCandidates,
    };

    const CODEX_URL: &str = "https://chatgpt.example.test/codex";

    fn codex(name: &str, base_url: &str) -> ProviderView {
        ProviderView {
            kind: ProviderKind::OpenaiCodex,
            base_url: base_url.into(),
            credential: CredentialRef::Keyring {
                service: "evorch".into(),
                account: format!("{name}-account"),
            },
            ..provider(name)
        }
    }

    fn snapshot_reply(providers: Vec<ProviderView>) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
            SettingsSnapshot {
                include_notices: Vec::new(),
                resident_sessions: None,
                revision: revision('a'),
                applied_revision: Some(revision('a')),
                apply_failure: None,
                document: DOCUMENT.into(),
                providers,
                problem: None,
                provider_templates: provider_templates(),
            },
        )))))
    }

    fn loaded_with(providers: Vec<ProviderView>) -> Harness<'static, Screen> {
        let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
        let first = asked(&mut screen);
        answer(&mut screen, first[0].tag, snapshot_reply(providers));
        screen.set_size(egui::vec2(1100.0, 1700.0));
        screen
    }

    /// The credential of `profile` as the core reads it: signed in (a fingerprint and an
    /// expiry), or nothing stored.
    fn signed_in(profile: &str, fingerprint: u64, expires_at_unix: u64) -> CredentialSlot {
        CredentialSlot {
            sdk: None,
            state: CredentialState::Present {
                expires_at_unix: Some(expires_at_unix),
            },
            fingerprint: Some(CredentialFingerprint(fingerprint)),
            ..signed_out(profile)
        }
    }

    fn signed_out(profile: &str) -> CredentialSlot {
        CredentialSlot {
            sdk: None,
            profile: profile.into(),
            kind: ProviderKind::OpenaiCodex,
            storage: codex(profile, CODEX_URL).credential,
            state: CredentialState::Missing,
            login: Some(LoginMethod::Codex),
            fingerprint: None,
        }
    }

    fn status(slots: Vec<CredentialSlot>) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::Status(AuthStatus {
            revision: Revision(1),
            slots,
        }))))
    }

    /// Answers what the screen asks the core until it asks no more: the settings (`providers`),
    /// the providers read again for the credentials, and the credential status (`status`).
    /// Returns everything else it asked.
    fn answer_core(
        screen: &mut Harness<'static, Screen>,
        providers: &[ProviderView],
        status: &FeatureReply,
    ) -> Vec<FeatureAction> {
        let mut others = Vec::new();
        for _ in 0..8 {
            let sent = asked(screen);
            if sent.is_empty() {
                break;
            }
            for action in sent {
                match &action.request {
                    FeatureRequest::Query(Query::Settings(
                        SettingsQuery::GetSettingsSnapshot {},
                    )) => answer(screen, action.tag, snapshot_reply(providers.to_vec())),
                    FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {})) => {
                        answer(screen, action.tag, status.clone());
                    }
                    FeatureRequest::Command(Command::Auth(AuthCommand::RefreshCredentials(
                        refresh,
                    ))) => answer(
                        screen,
                        action.tag,
                        auth_reply(auth_view(
                            &refresh.operation_id,
                            AuthOperationKind::RefreshStatus,
                            OperationState::Ready,
                        )),
                    ),
                    _ => others.push(action),
                }
            }
        }
        others
    }

    fn auth_view(
        id: &OperationId,
        kind: AuthOperationKind,
        state: OperationState,
    ) -> AuthOperationView {
        AuthOperationView {
            operation: OperationView {
                operation_id: id.clone(),
                state,
                revision: Revision(1),
                result: None,
            },
            kind,
            profile: Some("work".into()),
            message: None,
        }
    }

    fn auth_reply(view: AuthOperationView) -> FeatureReply {
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Auth(
            AuthResult::Operation(view),
        ))))
    }

    fn fetches_in(actions: &[FeatureAction]) -> Vec<(u64, FetchProviderModels)> {
        actions
            .iter()
            .filter_map(|action| match &action.request {
                FeatureRequest::Command(Command::Settings(
                    SettingsCommand::FetchProviderModels(fetch),
                )) => Some((action.tag, fetch.clone())),
                _ => None,
            })
            .collect()
    }

    fn fetches(screen: &mut Harness<'static, Screen>) -> Vec<(u64, FetchProviderModels)> {
        fetches_in(&asked(screen))
    }

    fn settings<'a>(screen: &'a mut Harness<'static, Screen>) -> &'a mut SettingsFeature {
        screen
            .state_mut()
            .feature
            .as_settings_mut()
            .expect("the settings feature")
    }

    /// Opens Providers over `providers` and answers the core with the credential `status`.
    /// Returns the account reads asked, answered as pending.
    fn open_settled(
        screen: &mut Harness<'static, Screen>,
        providers: &[ProviderView],
        status: &FeatureReply,
    ) -> Vec<FetchProviderModels> {
        settings(screen).open_modal(SettingsTab::Providers);
        screen.run_steps(4);
        let sent = fetches_in(&answer_core(screen, providers, status));
        for (tag, fetch) in &sent {
            pending(screen, *tag, fetch);
        }
        sent.into_iter().map(|(_, fetch)| fetch).collect()
    }

    fn close(screen: &mut Harness<'static, Screen>) {
        settings(screen).close_modal();
        screen.run_steps(4);
    }

    /// The core announces a new credential status, and it is read as `reply`. Returns the
    /// account reads asked after it, answered as pending.
    fn status_changes(
        screen: &mut Harness<'static, Screen>,
        providers: &[ProviderView],
        reply: &FeatureReply,
    ) -> Vec<FetchProviderModels> {
        screen
            .state_mut()
            .feature
            .event(&UiEvent::Auth(AuthEvent::CredentialStatusChanged {
                revision: Revision(2),
            }));
        let sent = fetches_in(&answer_core(screen, providers, reply));
        for (tag, fetch) in &sent {
            pending(screen, *tag, fetch);
        }
        sent.into_iter().map(|(_, fetch)| fetch).collect()
    }

    fn pending(screen: &mut Harness<'static, Screen>, tag: u64, fetch: &FetchProviderModels) {
        answer(
            screen,
            tag,
            command_reply(view(
                &fetch.operation_id,
                SettingsOperationKind::FetchProviderModels,
                OperationState::Pending,
            )),
        );
    }

    fn ended(screen: &mut Harness<'static, Screen>, id: &OperationId, state: OperationState) {
        let mut ended = view(id, SettingsOperationKind::FetchProviderModels, state);
        ended.message = Some("the provider answered HTTP 502".into());
        screen.state_mut().feature.event(&completed(ended));
        screen.run_steps(2);
    }

    fn failed(screen: &mut Harness<'static, Screen>, id: &OperationId) {
        ended(
            screen,
            id,
            OperationState::Failed {
                code: ErrorCode::Internal,
            },
        );
    }

    /// Answers the read of what finished fetch `id` found.
    fn read_found(
        screen: &mut Harness<'static, Screen>,
        id: &OperationId,
        account: Option<AccountCapabilities>,
    ) {
        let reads: Vec<_> = settings_asked(screen)
            .into_iter()
            .filter(|action| {
                matches!(
                    query_of(action),
                    Query::Settings(SettingsQuery::GetProviderModels { operation_id }) if operation_id == id
                )
            })
            .collect();
        assert_eq!(reads.len(), 1, "the result is read once");
        answer(
            screen,
            reads[0].tag,
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
                ProviderModelCandidates {
                    account,
                    details: vec![
                        workbench_protocol::namespaces::settings::ModelCapabilities {
                            id: "gpt-5-codex".into(),
                            display_name: Some("GPT-5 Codex".into()),
                            reasoning_efforts: vec![],
                            default_reasoning_effort: None,
                            fast: CapabilityState::Supported,
                            ultrafast: CapabilityState::Unsupported,
                            daybreak_blue: CapabilityState::Supported,
                            daybreak_red: CapabilityState::Unsupported,
                        },
                    ],
                    ..candidates(id, &["gpt-5-codex"], false)
                },
            )))),
        );
    }

    /// The read `id` ended and found `blue` and `red`.
    fn answered(
        screen: &mut Harness<'static, Screen>,
        id: &OperationId,
        blue: CapabilityState,
        red: CapabilityState,
    ) {
        ended(screen, id, OperationState::Ready);
        read_found(screen, id, account_of(blue, red));
    }

    fn no_model_read(screen: &mut Harness<'static, Screen>) -> bool {
        settings_asked(screen).iter().all(|action| {
            !matches!(
                &action.request,
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetProviderModels { .. }))
            )
        })
    }

    /// Runs `f` with the context a feature gets while it renders, as the headless screen builds it.
    fn with_context(
        screen: &mut Screen,
        f: impl FnOnce(&mut dyn crate::core_client::features::Feature, &mut FeatureContext<'_>),
    ) {
        let capabilities = [Capability::Queries, Capability::Commands];
        let view = FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &capabilities,
            cache: &screen.cache,
            selection: &screen.selection,
        };
        let mut ctx = FeatureContext {
            data: &mut crate::core_client::features::data::DataInbox::default(),
            feature: screen.feature.id(),
            view,
            frame: &mut screen.frame,
        };
        f(screen.feature.as_mut(), &mut ctx);
    }

    fn account_of(blue: CapabilityState, red: CapabilityState) -> Option<AccountCapabilities> {
        Some(AccountCapabilities {
            daybreak_blue: blue,
            daybreak_red: red,
        })
    }

    fn work() -> Vec<ProviderView> {
        vec![codex("work", CODEX_URL)]
    }

    // Given: a saved Codex provider whose credential the core holds
    // When: its ACCOUNT is opened and the screen is drawn again and again
    // Then: the core is asked for its models once, by provider name and revision only
    #[test]
    fn opening_the_account_of_a_codex_provider_reads_its_models_once() {
        let mut screen = loaded_with(work());
        let sent = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        );
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].provider, "work");
        assert_eq!(sent[0].expected_revision, revision('a'));
        screen.get_by_label_contains("Reading the account's models");
        screen.run_steps(8);
        assert!(
            fetches(&mut screen).is_empty(),
            "drawing does not ask again"
        );
    }

    // Given: Providers just opened, so the credential status is being read again
    // When: the screen is drawn before that status is in, or the core has not read the
    //       credential store yet
    // Then: nothing is asked and no earlier answer is shown; the status that settles it asks
    //       once
    #[test]
    fn nothing_is_asked_or_shown_while_the_credential_is_unsettled() {
        let mut screen = loaded_with(work());
        let first = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        );
        answered(
            &mut screen,
            &first[0].operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        screen.get_by_label("Daybreak Blue: Available");
        close(&mut screen);

        settings(&mut screen).open_modal(SettingsTab::Providers);
        screen.run_steps(6);
        screen.get_by_label_contains("Checking the sign-in");
        assert!(screen.query_by_label("Daybreak Blue: Available").is_none());

        let unread = CredentialSlot {
            sdk: None,
            state: CredentialState::Unknown,
            ..signed_out("work")
        };
        let others = answer_core(&mut screen, &work(), &status(vec![unread]));
        assert!(
            fetches_in(&others).is_empty(),
            "nothing before the status is in, nor for a slot the core has not read"
        );
        screen.get_by_label_contains("Checking the sign-in");

        let sent = status_changes(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 2, 100)]),
        );
        assert_eq!(sent.len(), 1);
        assert!(screen.query_by_label("Daybreak Blue: Available").is_none());
    }

    // Given: providers that are not a Codex subscription
    // When: Providers is opened
    // Then: nothing is asked for their account
    #[test]
    fn other_providers_have_no_account_read() {
        let mut screen = loaded('a');
        screen.set_size(egui::vec2(1100.0, 1700.0));
        let sent = open_settled(&mut screen, &[provider("local")], &status(vec![]));
        assert!(sent.is_empty());
        assert!(screen.query_by_label_contains("Daybreak").is_none());
    }

    // Given: the account's read ended
    // Then: each program says what the core counted, Blue and Red apart; a core that
    //       sent no summary reads as unknown
    #[test]
    fn each_daybreak_program_shows_what_the_account_offers() {
        for (account, blue, red) in [
            (
                account_of(CapabilityState::Supported, CapabilityState::Unsupported),
                "Available",
                "Not offered",
            ),
            (
                account_of(CapabilityState::Unknown, CapabilityState::Supported),
                "Unknown",
                "Available",
            ),
            (None, "Unknown", "Unknown"),
        ] {
            let mut screen = loaded_with(work());
            let fetch = open_settled(
                &mut screen,
                &work(),
                &status(vec![signed_in("work", 1, 100)]),
            )
            .remove(0);
            ended(&mut screen, &fetch.operation_id, OperationState::Ready);
            read_found(&mut screen, &fetch.operation_id, account);
            screen.get_by_label(&format!("Daybreak Blue: {blue}"));
            screen.get_by_label(&format!("Daybreak Red: {red}"));
            screen.run_steps(6);
            assert!(fetches(&mut screen).is_empty());
        }
    }

    // Given: the read failed
    // Then: the failure is shown, drawing does not repeat it, and Retry asks once more
    #[test]
    fn a_failed_read_is_repeated_only_by_retry() {
        let mut screen = loaded_with(work());
        let fetch = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);
        failed(&mut screen, &fetch.operation_id);
        screen.get_by_label_contains("could not be read: the provider answered HTTP 502");
        screen.run_steps(8);
        assert!(
            fetches(&mut screen).is_empty(),
            "a failure is not repeated by drawing"
        );

        screen.get_by_label("Retry reading Daybreak access").click();
        let again = fetches(&mut screen);
        assert_eq!(again.len(), 1);
        assert_ne!(again[0].1.operation_id, fetch.operation_id);
        screen.get_by_label_contains("Reading the account's models");
    }

    // Given: a read in flight
    // When: the saved connection of the provider changes
    // Then: it is read again for the new connection, and the answer to the old one is dropped
    #[test]
    fn a_changed_connection_drops_the_old_answer_and_reads_again() {
        let mut screen = loaded_with(work());
        let old = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);

        read_snapshot(
            &mut screen,
            'b',
            vec![codex("work", "https://other.example.test/codex")],
            None,
        );
        let (tag, new) = fetches(&mut screen).remove(0);
        assert_eq!(new.expected_revision, revision('b'));
        pending(&mut screen, tag, &new);

        ended(&mut screen, &old.operation_id, OperationState::Ready);
        assert!(no_model_read(&mut screen), "the replaced read is not read");
        screen.get_by_label_contains("Reading the account's models");

        answered(
            &mut screen,
            &new.operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        screen.get_by_label("Daybreak Blue: Available");
    }

    // Given: a connection that does not change
    // When: the model-list panel is used for the same provider
    // Then: the account card keeps its own answer
    #[test]
    fn the_model_list_panel_and_the_account_do_not_take_each_others_answers() {
        let mut screen = loaded_with(work());
        let account = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);

        screen.get_by_label("Fetch models").click();
        let (tag, panel) = fetches(&mut screen).remove(0);
        pending(&mut screen, tag, &panel);
        assert_ne!(panel.operation_id, account.operation_id);

        ended(&mut screen, &panel.operation_id, OperationState::Ready);
        read_found(&mut screen, &panel.operation_id, None);
        screen.get_by_label_contains("1 available");
        screen.get_by_label_contains("Reading the account's models");

        answered(
            &mut screen,
            &account.operation_id,
            CapabilityState::Unsupported,
            CapabilityState::Unsupported,
        );
        screen.get_by_label("Daybreak Blue: Not offered");
        screen.get_by_label_contains("1 available");
    }

    // Given: a read in flight for the account of a saved provider
    // When: another client signs in again to that profile: only a new fingerprint tells, the
    //       state and the expiry read the same
    // Then: the account is read again once, and the late answer of the old read is not shown
    #[test]
    fn a_sign_in_elsewhere_reads_again_and_does_not_show_the_old_answer() {
        let mut screen = loaded_with(work());
        let old = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);
        let new = status_changes(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 2, 100)]),
        );
        assert_eq!(new.len(), 1);
        assert_ne!(new[0].operation_id, old.operation_id);

        ended(&mut screen, &old.operation_id, OperationState::Ready);
        assert!(no_model_read(&mut screen), "the replaced read is not read");
        screen.get_by_label_contains("Reading the account's models");

        answered(
            &mut screen,
            &new[0].operation_id,
            CapabilityState::Supported,
            CapabilityState::Unsupported,
        );
        screen.get_by_label("Daybreak Blue: Available");
        assert!(fetches(&mut screen).is_empty());
    }

    // Given: a read in flight
    // When: another client signs in, and the read's answer arrives while the new status is
    //       being read
    // Then: nothing is shown or asked until that status is in; then the answer, which was made
    //       with the earlier credential, is not shown and the account is read once
    #[test]
    fn an_answer_that_arrives_while_the_status_is_read_is_not_taken_for_the_new_credential() {
        let mut screen = loaded_with(work());
        let old = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);
        status_changed(&mut screen);
        let status_query = asked(&mut screen)
            .into_iter()
            .find(|action| {
                matches!(
                    &action.request,
                    FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {}))
                )
            })
            .expect("the new status is read");
        answered(
            &mut screen,
            &old.operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        assert!(screen.query_by_label("Daybreak Blue: Available").is_none());
        screen.get_by_label_contains("Checking the sign-in");
        assert!(fetches(&mut screen).is_empty());

        answer(
            &mut screen,
            status_query.tag,
            status(vec![signed_in("work", 2, 100)]),
        );
        let sent = fetches(&mut screen);
        assert_eq!(sent.len(), 1);
        assert!(screen.query_by_label("Daybreak Blue: Available").is_none());
    }

    // Given: an answer for the account that is shown
    // When: another client signs in again to that profile
    // Then: the old answer is no longer shown and the account is read again
    #[test]
    fn a_sign_in_elsewhere_replaces_a_shown_answer() {
        let mut screen = loaded_with(work());
        let old = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);
        answered(
            &mut screen,
            &old.operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        screen.get_by_label("Daybreak Blue: Available");

        let sent = status_changes(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 2, 100)]),
        );
        assert_eq!(sent.len(), 1, "read again");
        assert!(screen.query_by_label("Daybreak Blue: Available").is_none());
        screen.get_by_label_contains("Reading the account's models");
    }

    // Given: a shown answer
    // When: the status changes with a new expiry but the same credential fingerprint
    // Then: nothing is asked and the answer stays
    #[test]
    fn a_new_expiry_of_the_same_credential_reads_nothing() {
        let mut screen = loaded_with(work());
        let read = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);
        answered(
            &mut screen,
            &read.operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        let sent = status_changes(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 900)]),
        );
        assert!(sent.is_empty());
        screen.get_by_label("Daybreak Blue: Available");
    }

    // Given: the read failed
    // When: the settings are closed and opened again, the connection and credential unchanged
    // Then: nothing is asked and the failure is still shown; only Retry asks
    #[test]
    fn a_failed_read_survives_closing_and_opening_the_settings() {
        let mut screen = loaded_with(work());
        let signed = status(vec![signed_in("work", 1, 100)]);
        let fetch = open_settled(&mut screen, &work(), &signed).remove(0);
        failed(&mut screen, &fetch.operation_id);
        close(&mut screen);
        assert!(
            open_settled(&mut screen, &work(), &signed).is_empty(),
            "no read without Retry"
        );
        screen.get_by_label_contains("could not be read");
        screen.get_by_label("Retry reading Daybreak access").click();
        assert_eq!(fetches(&mut screen).len(), 1);
    }

    // Given: a read in flight when the settings are closed
    // When: it fails while they are closed, and they are opened again with the same
    //       connection and credential
    // Then: the failure is shown and nothing is asked until Retry
    #[test]
    fn a_read_that_fails_after_the_settings_closed_keeps_its_failure() {
        let mut screen = loaded_with(work());
        let signed = status(vec![signed_in("work", 1, 100)]);
        let fetch = open_settled(&mut screen, &work(), &signed).remove(0);
        close(&mut screen);
        failed(&mut screen, &fetch.operation_id);
        assert!(
            open_settled(&mut screen, &work(), &signed).is_empty(),
            "no read without Retry"
        );
        screen.get_by_label_contains("could not be read: the provider answered HTTP 502");
        screen.get_by_label("Retry reading Daybreak access").click();
        assert_eq!(fetches(&mut screen).len(), 1);
    }

    // Given: a read in flight when the settings are closed
    // When: it succeeds while they are closed, and they are opened again
    // Then: its answer is shown and nothing is asked
    #[test]
    fn a_read_that_succeeds_after_the_settings_closed_is_shown_on_opening() {
        let mut screen = loaded_with(work());
        let signed = status(vec![signed_in("work", 1, 100)]);
        let fetch = open_settled(&mut screen, &work(), &signed).remove(0);
        close(&mut screen);
        answered(
            &mut screen,
            &fetch.operation_id,
            CapabilityState::Supported,
            CapabilityState::Unsupported,
        );
        assert!(open_settled(&mut screen, &work(), &signed).is_empty());
        screen.get_by_label("Daybreak Blue: Available");
    }

    /// A read that failed for a profile not signed in, then the settings closed and the core
    /// restarted (this screen reconnects).
    fn failed_then_reconnected() -> Harness<'static, Screen> {
        let mut screen = loaded_with(work());
        let fetch = open_settled(&mut screen, &work(), &status(vec![signed_out("work")])).remove(0);
        failed(&mut screen, &fetch.operation_id);
        close(&mut screen);
        screen.state_mut().feature.reset();
        assert!(fetches_in(&answer_core(&mut screen, &work(), &status(vec![]))).is_empty());
        screen
    }

    // Given: a read that failed while the profile was not signed in, the settings closed and a
    //        reconnect to a restarted core
    // When: another client signs in, and ACCOUNT is opened again
    // Then: the old failure is not shown and the account is read once
    #[test]
    fn a_sign_in_elsewhere_after_a_reconnect_reads_again() {
        let mut screen = failed_then_reconnected();
        let sent = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        );
        assert_eq!(sent.len(), 1);
        assert!(
            screen
                .query_by_label_contains("could not be read")
                .is_none()
        );
        screen.get_by_label_contains("Reading the account's models");
    }

    // Given: the same, but nobody signed in
    // When: ACCOUNT is opened again
    // Then: the failure is still shown and nothing is asked until Retry
    #[test]
    fn a_reconnect_without_a_new_sign_in_keeps_the_failure() {
        let mut screen = failed_then_reconnected();
        assert!(open_settled(&mut screen, &work(), &status(vec![signed_out("work")])).is_empty());
        screen.get_by_label_contains("could not be read");
    }

    // Given: a shown answer for a signed-in profile
    // When: the screen reconnects and the core holds the same credential
    // Then: the answer is shown again and nothing is asked
    #[test]
    fn a_reconnect_with_the_same_credential_reads_nothing() {
        let mut screen = loaded_with(work());
        let signed = status(vec![signed_in("work", 1, 100)]);
        let read = open_settled(&mut screen, &work(), &signed).remove(0);
        answered(
            &mut screen,
            &read.operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        screen.state_mut().feature.reset();
        assert!(fetches_in(&answer_core(&mut screen, &work(), &signed)).is_empty());
        screen.get_by_label("Daybreak Blue: Available");
    }

    /// Signs `work` in from this screen and returns the login's operation, its end not seen.
    fn sign_in_here(screen: &mut Harness<'static, Screen>) -> OperationId {
        screen.get_by_label("Continue with ChatGPT").click();
        let sent = asked(screen);
        let start = sent
            .iter()
            .find_map(|action| match &action.request {
                FeatureRequest::Command(Command::Auth(AuthCommand::StartLogin(start))) => {
                    Some((action.tag, start.operation_id.clone()))
                }
                _ => None,
            })
            .expect("the login starts");
        answer(
            screen,
            start.0,
            auth_reply(auth_view(
                &start.1,
                AuthOperationKind::Login,
                OperationState::Pending,
            )),
        );
        // The login's page is asked for and not answered: what is tested is its end.
        let _ = asked(screen);
        start.1
    }

    fn login_ended(screen: &mut Harness<'static, Screen>, id: &OperationId) {
        screen
            .state_mut()
            .feature
            .event(&UiEvent::Auth(AuthEvent::AuthOperationCompleted {
                operation: auth_view(id, AuthOperationKind::Login, OperationState::Ready),
            }));
    }

    fn status_changed(screen: &mut Harness<'static, Screen>) {
        screen
            .state_mut()
            .feature
            .event(&UiEvent::Auth(AuthEvent::CredentialStatusChanged {
                revision: Revision(2),
            }));
    }

    // Given: a profile signed in from this screen, whose read failed while it was signed out
    // When: the login's end, the status change and the status reply arrive in either order,
    //       with the screen drawn between them
    // Then: the account is read exactly once
    #[test]
    fn a_sign_in_here_is_read_once_whatever_the_order_of_its_notices() {
        for login_first in [true, false] {
            let mut screen = loaded_with(work());
            let fetch =
                open_settled(&mut screen, &work(), &status(vec![signed_out("work")])).remove(0);
            failed(&mut screen, &fetch.operation_id);
            let login = sign_in_here(&mut screen);
            let new = status(vec![signed_in("work", 1, 100)]);
            let mut sent = Vec::new();
            if login_first {
                login_ended(&mut screen, &login);
                screen.run_steps(2);
                status_changed(&mut screen);
                sent.extend(fetches_in(&answer_core(&mut screen, &work(), &new)));
            } else {
                status_changed(&mut screen);
                sent.extend(fetches_in(&answer_core(&mut screen, &work(), &new)));
                login_ended(&mut screen, &login);
                sent.extend(fetches_in(&answer_core(&mut screen, &work(), &new)));
            }
            screen.run_steps(6);
            sent.extend(fetches(&mut screen));
            assert_eq!(sent.len(), 1, "login first: {login_first}");
        }
    }

    // Given: two saved Codex providers, the read of the first failed
    // When: the second is chosen, then the first again
    // Then: each is read once; the first's failure is shown again without a new read
    #[test]
    fn going_back_to_a_provider_does_not_read_it_again() {
        let providers = vec![codex("home", CODEX_URL), codex("work", CODEX_URL)];
        let signed = status(vec![signed_in("home", 1, 100), signed_in("work", 2, 100)]);
        let mut screen = loaded_with(providers.clone());
        let first = open_settled(&mut screen, &providers, &signed);
        assert_eq!(first.len(), 1);
        let shown = first[0].provider.clone();
        let other = if shown == "home" { "work" } else { "home" };
        failed(&mut screen, &first[0].operation_id);

        screen.get_by_role_and_label(Role::Button, other).click();
        screen.run_steps(4);
        let second = fetches(&mut screen);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].1.provider, other);

        screen.get_by_role_and_label(Role::Button, &shown).click();
        screen.run_steps(4);
        assert!(fetches(&mut screen).is_empty());
        screen.get_by_label_contains("could not be read");
    }

    // Given: a shown answer for a saved Codex provider
    // When: another client saves the provider with another credential reference, and the
    //       credential status follows it only once the core reads the providers again
    // Then: nothing is asked with the credential of the old reference; the core is asked to
    //       read the providers again, and the account is read once, with the new credential
    #[test]
    fn a_credential_reference_changed_elsewhere_is_read_once_after_the_status_follows() {
        let mut screen = loaded_with(work());
        let read = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);
        answered(
            &mut screen,
            &read.operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        let moved = vec![ProviderView {
            credential: CredentialRef::Keyring {
                service: "evorch".into(),
                account: "moved-account".into(),
            },
            ..codex("work", CODEX_URL)
        }];
        let followed = status(vec![CredentialSlot {
            sdk: None,
            storage: moved[0].credential.clone(),
            ..signed_in("work", 2, 100)
        }]);
        read_snapshot(&mut screen, 'b', moved.clone(), None);
        let first = asked(&mut screen);
        assert!(
            fetches_in(&first).is_empty(),
            "nothing with the old credential"
        );
        assert!(
            first.iter().any(|action| matches!(
                &action.request,
                FeatureRequest::Command(Command::Auth(AuthCommand::RefreshCredentials(_)))
            )),
            "the core reads the providers again: {first:?}"
        );
        // Put back what was asked, to be answered as the core does.
        screen.state_mut().frame.actions.extend(first);
        let mut reads = fetches_in(&answer_core(&mut screen, &moved, &followed)).len();
        reads += status_changes(&mut screen, &moved, &followed).len();
        assert_eq!(reads, 1);
        assert!(screen.query_by_label("Daybreak Blue: Available").is_none());
    }

    // Given: a card shown through a sequence of changes
    // Then: the reads asked are the changes of (connection, credential) while it is shown,
    //       counting the first, plus each Retry; nothing else (a new expiry, a reconnect, a
    //       close and open, a status read again) asks
    #[test]
    fn reads_are_the_changes_of_connection_and_credential_plus_retries() {
        let other = vec![codex("work", "https://other.example.test/codex")];
        let fingerprint = |n| status(vec![signed_in("work", n, 100)]);
        let mut changes = 0;
        let mut retries = 0;
        let mut reads = 0;
        let mut screen = loaded_with(work());

        let sent = open_settled(&mut screen, &work(), &fingerprint(1));
        changes += 1;
        reads += sent.len();
        answered(
            &mut screen,
            &sent[0].operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );

        reads += status_changes(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 900)]),
        )
        .len();
        reads += status_changes(&mut screen, &work(), &fingerprint(1)).len();

        let sent = status_changes(&mut screen, &work(), &fingerprint(2));
        changes += 1;
        reads += sent.len();

        screen.state_mut().feature.reset();
        reads += fetches_in(&answer_core(&mut screen, &work(), &fingerprint(2))).len();
        close(&mut screen);
        reads += open_settled(&mut screen, &work(), &fingerprint(2)).len();

        screen.get_by_label("Retry reading Daybreak access").click();
        retries += 1;
        let sent = fetches(&mut screen);
        reads += sent.len();
        for (tag, fetch) in &sent {
            pending(&mut screen, *tag, fetch);
        }

        read_snapshot(&mut screen, 'b', other.clone(), None);
        changes += 1;
        reads += fetches(&mut screen).len();

        reads += status_changes(&mut screen, &other, &fingerprint(2)).len();
        assert_eq!(reads, changes + retries);
        assert_eq!(reads, 4);
    }

    // Given: the screen of Routing or a picker, which draws no ACCOUNT card
    // When: it asks for the account of a saved Codex provider whose credential is settled
    // Then: the same command goes out once, and a later ask for the same connection joins it
    #[test]
    fn a_request_without_drawing_the_card_uses_the_same_path_and_joins() {
        let providers = vec![codex("home", CODEX_URL), codex("work", CODEX_URL)];
        let signed = status(vec![signed_in("home", 1, 100), signed_in("work", 2, 100)]);
        let mut screen = loaded_with(providers.clone());
        let shown = open_settled(&mut screen, &providers, &signed);
        let other = if shown[0].provider == "home" {
            "work"
        } else {
            "home"
        };
        let view = codex(other, CODEX_URL);
        for _ in 0..2 {
            with_context(screen.state_mut(), |feature, ctx| {
                feature
                    .as_settings_mut()
                    .expect("the settings feature")
                    .request_account_capabilities(ctx, &revision('a'), &view);
            });
        }
        let sent = fetches(&mut screen);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].1.provider, other);
    }

    /// What `providers` moved to: the same Codex profile whose credential is saved elsewhere.
    fn moved_away() -> Vec<ProviderView> {
        vec![ProviderView {
            credential: CredentialRef::Keyring {
                service: "evorch".into(),
                account: "moved-account".into(),
            },
            ..codex("work", CODEX_URL)
        }]
    }

    /// Answers what the screen asks (settings with `providers`, statuses with `status`) except
    /// the request that the core read the providers again, which is returned unanswered.
    fn answer_but_the_refresh(
        screen: &mut Harness<'static, Screen>,
        providers: &[ProviderView],
        status: &FeatureReply,
    ) -> (u64, OperationId) {
        let mut refresh = None;
        for _ in 0..4 {
            for action in asked(screen) {
                match &action.request {
                    FeatureRequest::Query(Query::Settings(
                        SettingsQuery::GetSettingsSnapshot {},
                    )) => answer(screen, action.tag, snapshot_reply(providers.to_vec())),
                    FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {})) => {
                        answer(screen, action.tag, status.clone());
                    }
                    FeatureRequest::Command(Command::Auth(AuthCommand::RefreshCredentials(
                        asked,
                    ))) => refresh = Some((action.tag, asked.operation_id.clone())),
                    _ => {}
                }
            }
        }
        refresh.expect("the core is asked to read the providers again")
    }

    // Given: a shown answer, and the settings opened again, so the core is asked to read the
    //        providers again
    // When: before that read ends, a snapshot arrives in which the credential reference moved;
    //       then the read ends and the status after it still names the old reference (the core
    //       read the providers before the change)
    // Then: the account does not stay unsettled: the status is read again after a new read of
    //       the providers, and the account is read once, for the moved reference
    #[test]
    fn a_reference_that_moves_while_the_providers_are_read_again_is_settled() {
        let mut screen = loaded_with(work());
        let old = status(vec![signed_in("work", 1, 100)]);
        let read = open_settled(&mut screen, &work(), &old).remove(0);
        answered(
            &mut screen,
            &read.operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        close(&mut screen);
        settings(&mut screen).open_modal(SettingsTab::Providers);
        screen.run_steps(4);
        let (tag, refresh) = answer_but_the_refresh(&mut screen, &work(), &old);

        let moved = moved_away();
        read_snapshot(&mut screen, 'b', moved.clone(), None);
        answer(
            &mut screen,
            tag,
            auth_reply(auth_view(
                &refresh,
                AuthOperationKind::RefreshStatus,
                OperationState::Ready,
            )),
        );
        // The status read after that read: the old reference, which no longer is saved.
        for action in asked(&mut screen) {
            if matches!(
                &action.request,
                FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {}))
            ) {
                answer(&mut screen, action.tag, old.clone());
            } else {
                screen.state_mut().frame.actions.push(action);
            }
        }
        let followed = status(vec![CredentialSlot {
            sdk: None,
            storage: moved[0].credential.clone(),
            ..signed_in("work", 2, 100)
        }]);
        let mut reads = fetches_in(&answer_core(&mut screen, &moved, &followed)).len();
        screen.run_steps(4);
        reads += fetches(&mut screen).len();
        assert_eq!(reads, 1, "read once for the moved reference");
        assert!(
            screen
                .query_by_label_contains("Checking the sign-in")
                .is_none()
        );
    }

    // Given: a saved Codex provider, the settings never opened (so the credential status was
    //        never read)
    // When: the chat's model picker shows it (it asks for its model list) and the screen is
    //       drawn again and again
    // Then: the credential status is read first (the core reads the providers again), then the
    //       account's models are read once; what the read found is offered by profile
    #[test]
    fn the_model_picker_reads_a_model_list_without_the_account_card() {
        let mut screen = loaded_with(work());
        assert!(fetches(&mut screen).is_empty());
        let signed = status(vec![signed_in("work", 1, 100)]);
        let mut sent = Vec::new();
        for _ in 0..3 {
            settings(&mut screen).want_model_capabilities(["work".to_owned()]);
            screen.run_steps(2);
            sent.extend(fetches_in(&answer_core(&mut screen, &work(), &signed)));
        }
        assert_eq!(sent.len(), 1, "{sent:?}");
        let (tag, fetch) = sent.remove(0);
        assert_eq!(fetch.provider, "work");
        pending(&mut screen, tag, &fetch);
        assert!(settings(&mut screen).model_capabilities().is_empty());
        answered(
            &mut screen,
            &fetch.operation_id,
            CapabilityState::Supported,
            CapabilityState::Unsupported,
        );
        let lists = settings(&mut screen).model_capabilities();
        assert_eq!(
            lists["work"]
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            vec!["gpt-5-codex"]
        );
        // Nothing of it was drawn: the settings stay closed.
        assert!(screen.query_by_label_contains("Daybreak Blue").is_none());
    }

    /// The core announces settings saved at `saved` and applied at `applied`, and the screen
    /// reads them (the providers unchanged).
    fn saved_not_applied(screen: &mut Harness<'static, Screen>, saved: char, applied: char) {
        screen.state_mut().feature.event(&UiEvent::Settings(
            SettingsEvent::SettingsSnapshotChanged {
                revision: revision(saved),
                applied_revision: Some(revision(applied)),
            },
        ));
        screen.run_steps(2);
        let read = settings_asked(screen);
        assert_eq!(read.len(), 1);
        answer(
            screen,
            read[0].tag,
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
                SettingsSnapshot {
                    include_notices: Vec::new(),
                    resident_sessions: None,
                    revision: revision(saved),
                    applied_revision: Some(revision(applied)),
                    apply_failure: None,
                    document: DOCUMENT.into(),
                    providers: work(),
                    problem: None,
                    provider_templates: provider_templates(),
                },
            ))))),
        );
    }

    // Given: the model list of a saved Codex provider read while the saved settings are the
    //        applied ones
    // When: a save is not applied yet, and then it is
    // Then: the chat's model picker is given nothing while the saved settings are not the ones
    //       that run the next input (Routing still reads the saved lists); once they are applied
    //       the same list is given again without a new read
    #[test]
    fn the_picker_is_given_model_lists_only_for_the_applied_settings() {
        let mut screen = loaded_with(work());
        let read = open_settled(
            &mut screen,
            &work(),
            &status(vec![signed_in("work", 1, 100)]),
        )
        .remove(0);
        answered(
            &mut screen,
            &read.operation_id,
            CapabilityState::Supported,
            CapabilityState::Supported,
        );
        assert!(
            settings(&mut screen)
                .applied_model_capabilities()
                .contains_key("work")
        );

        saved_not_applied(&mut screen, 'b', 'a');
        assert!(
            settings(&mut screen)
                .model_capabilities()
                .contains_key("work")
        );
        assert!(
            settings(&mut screen)
                .applied_model_capabilities()
                .is_empty()
        );

        saved_not_applied(&mut screen, 'b', 'b');
        assert!(
            settings(&mut screen)
                .applied_model_capabilities()
                .contains_key("work")
        );
        screen.run_steps(4);
        assert!(fetches(&mut screen).is_empty());

        // A held snapshot whose re-read failed is not known to be the applied one either.
        screen.state_mut().feature.event(&UiEvent::Settings(
            SettingsEvent::SettingsSnapshotChanged {
                revision: revision('c'),
                applied_revision: Some(revision('b')),
            },
        ));
        screen.run_steps(2);
        let read = settings_asked(&mut screen);
        assert_eq!(read.len(), 1);
        answer(
            &mut screen,
            read[0].tag,
            FeatureReply::Query(Err(FeatureError::new("the core is not reachable"))),
        );
        assert!(
            settings(&mut screen)
                .applied_model_capabilities()
                .is_empty()
        );
    }
}

mod cloud_token;
mod codex;
mod draft_key;
mod initial_routing_review;
mod onboarding;
mod openrouter;
mod resident_limit;
mod snapshot_error;
// ---- the Max concurrent requests field of a provider the form cannot write back ----

const LIMIT_LABEL: &str = "Max concurrent requests";

/// A read-only OpenAI API profile `local` (capped at 3) beside the editable `other`, read at `a`.
fn loaded_with_read_only_limit() -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    let mut openai = provider("local");
    openai.kind = ProviderKind::GithubCopilot;
    openai.base_url = "https://api.openai.com/v1".into();
    openai.max_concurrent_requests = Some(3);
    let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(mut snapshot)))) =
        snapshot('a', 'a')
    else {
        unreachable!()
    };
    snapshot.providers = vec![openai, provider("other")];
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(snapshot)))),
    );
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    select_provider(&mut screen, "local");
    screen
}

fn type_limit(screen: &mut Harness<'static, Screen>, text: &str) {
    use egui::{Key, Modifiers};
    screen
        .get_by_role_and_label(Role::TextInput, LIMIT_LABEL)
        .focus();
    screen.run_steps(2);
    screen.key_press_modifiers(Modifiers::COMMAND, Key::A);
    screen.run_steps(2);
    screen
        .get_by_role_and_label(Role::TextInput, LIMIT_LABEL)
        .type_text(text);
    screen.run_steps(4);
}

fn limit_save(
    action: &crate::core_client::features::FeatureAction,
) -> workbench_protocol::namespaces::settings::SaveProviderRequestLimit {
    let SettingsCommand::SaveProviderRequestLimit(save) = settings_command(action).clone() else {
        panic!("a limit save was expected");
    };
    save
}

/// Another client changed the file: this screen reads `saved` with the same providers.
fn read_other_clients_change(screen: &mut Harness<'static, Screen>, saved: char) {
    read_other_clients_limit(screen, saved, 3);
}

/// Another client changed the file: this screen reads `saved` with `local` capped at `limit`.
fn read_other_clients_limit(screen: &mut Harness<'static, Screen>, saved: char, limit: u32) {
    screen.state_mut().feature.reset();
    let read = settings_asked(screen);
    assert_eq!(read.len(), 1);
    let mut openai = provider("local");
    openai.kind = ProviderKind::GithubCopilot;
    openai.max_concurrent_requests = Some(limit);
    answer_provider_read(screen, &read[0], saved, openai);
    screen.run_steps(2);
}

// Given: the limit field of a read-only provider, edited at revision `a`
// When: another client's change `b` is read, and the field is saved as it is, and then
//       reopened on the newest settings and saved again
// Then: the screen warns that saving will be refused and offers a re-read; the first save quotes
//       `a` (so the core refuses it as stale and the other client's change is kept); a stale
//       refusal leaves the typed text and the way to re-read; the re-read drops the text, and
//       the next save quotes `b`
#[test]
fn a_limit_of_a_read_only_provider_saves_against_the_revision_it_was_opened_from() {
    let mut screen = loaded_with_read_only_limit();
    type_limit(&mut screen, "7");
    read_other_clients_change(&mut screen, 'b');
    screen.get_by_label("Reopen with the latest settings");
    assert!(
        screen
            .query_all_by_label_contains("saving will be refused")
            .next()
            .is_some()
    );
    assert!(
        screen.query_all_by_value("7").next().is_some(),
        "what was typed is kept while a newer snapshot is read"
    );

    screen.get_by_label("Save limit").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let save = limit_save(&sent[0]);
    assert_eq!(save.expected_revision, revision('a'));
    assert_eq!(save.max_concurrent_requests, Some(7));
    let mut stale = view(
        &save.operation_id,
        SettingsOperationKind::SaveProviderRequestLimit,
        OperationState::Failed {
            code: ErrorCode::StaleRevision,
        },
    );
    stale.message = Some("the settings changed since this revision".into());
    screen.state_mut().feature.event(&completed(stale));
    screen.run_steps(4);
    let _ = asked(&mut screen);
    screen.get_by_label("Reopen with the latest settings");
    assert!(screen.query_all_by_value("7").next().is_some());

    screen
        .get_by_label("Reopen with the latest settings")
        .click();
    screen.run_steps(4);
    assert!(
        screen
            .query_all_by_label_contains("Reopen with the latest settings")
            .next()
            .is_none()
    );
    assert!(screen.query_all_by_value("3").next().is_some());
    type_limit(&mut screen, "9");
    screen.get_by_label("Save limit").click();
    let sent = asked(&mut screen);
    assert_eq!(limit_save(&sent[0]).expected_revision, revision('b'));
}

// Given: `07` typed into the limit field, and another client saving the same number as `7`
// When: that change is read as revision `b`
// Then: the field follows it and no warning that saving will be refused remains
#[test]
fn another_clients_equal_number_clears_the_outdated_warning_despite_spelling() {
    let mut screen = loaded_with_read_only_limit();
    type_limit(&mut screen, "07");
    read_other_clients_limit(&mut screen, 'b', 7);

    assert!(
        screen
            .query_all_by_label_contains("saving will be refused")
            .next()
            .is_none(),
        "the snapshot already holds the typed number"
    );
    assert!(
        screen
            .query_all_by_label_contains("Reopen with the latest settings")
            .next()
            .is_none()
    );
    assert!(screen.query_all_by_value("7").next().is_some());
}

#[test]
fn an_equivalent_leading_zero_request_limit_is_not_dirty() {
    let mut screen = loaded_with_read_only_limit();
    type_limit(&mut screen, "03");

    assert!(
        screen
            .get_by_label("Save limit")
            .accesskit_node()
            .is_disabled(),
        "a numerically unchanged limit has nothing to save"
    );
    assert!(
        screen
            .get_by_label("Discard limit")
            .accesskit_node()
            .is_disabled(),
        "a numerically unchanged limit has nothing to discard"
    );
    assert!(
        !screen
            .get_by_role_and_label(Role::Button, "other")
            .accesskit_node()
            .is_disabled(),
        "an equivalent value does not block provider selection"
    );

    let feature = screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature");
    feature.request_close();
    assert!(!feature.confirm_close);
    assert!(
        feature.modal.is_none(),
        "an equivalent value closes at once"
    );
}

// Given: a limit typed into the field of a read-only provider and not saved
// When: another provider is chosen, the modal is closed, and the text is discarded
// Then: the list stays on the provider and the close asks first, as for an edited form; after
//       Discard limit both are free again
#[test]
fn an_unsaved_limit_of_a_read_only_provider_blocks_leaving_and_asks_before_closing() {
    let mut screen = loaded_with_read_only_limit();
    screen.get_by_role_and_label(Role::Button, "other").click();
    screen.run();
    screen.get_by_role_and_label(Role::Button, "local").click();
    screen.run();
    screen.get_by_label(LIMIT_LABEL);

    type_limit(&mut screen, "7");
    assert!(
        screen
            .get_by_role_and_label(Role::Button, "other")
            .accesskit_node()
            .is_disabled(),
        "another provider cannot be chosen over unsaved text"
    );
    let feature = screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature");
    feature.request_close();
    assert!(feature.confirm_close, "the close asks first");
    assert!(feature.modal.is_some(), "and the modal stays");
    feature.confirm_close = false;

    screen.get_by_label("Discard limit").click();
    screen.run_steps(4);
    assert!(screen.query_all_by_value("3").next().is_some());
    assert!(
        !screen
            .get_by_role_and_label(Role::Button, "other")
            .accesskit_node()
            .is_disabled()
    );
    let feature = screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature");
    feature.request_close();
    assert!(!feature.confirm_close);
    assert!(feature.modal.is_none(), "an unedited field closes at once");
}

mod keyring_duplicate {
    use super::*;
    use workbench_protocol::namespaces::settings::ProviderInput;

    const WARNING: &str = super::super::provider_form::KEYRING_TAKEN_WARNING;

    fn stored(name: &str, kind: ProviderKind, account: &str) -> ProviderView {
        ProviderView {
            kind,
            credential: CredentialRef::Keyring {
                service: "evorch".into(),
                account: account.into(),
            },
            ..provider(name)
        }
    }

    /// A snapshot whose providers keep their keys and sign-ins under the accounts a new
    /// provider of each kind starts with, and `shared` under one a duplicate would copy.
    fn loaded_with_stored_accounts() -> Harness<'static, Screen> {
        let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
        let first = asked(&mut screen);
        let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(mut snapshot)))) =
            snapshot('a', 'a')
        else {
            unreachable!()
        };
        snapshot.providers = vec![
            provider("local"),
            stored("work", ProviderKind::OpenaiCompatible, "openai-compat"),
            stored("login-codex", ProviderKind::OpenaiCodex, "codex"),
            stored(
                "login-claude",
                ProviderKind::AnthropicSubscription,
                "claude",
            ),
            stored("login-cursor", ProviderKind::Cursor, "cursor"),
            stored("shared", ProviderKind::OpenaiCodex, "shared-login"),
        ];
        answer(
            &mut screen,
            first[0].tag,
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(snapshot)))),
        );
        screen.set_size(egui::vec2(1100.0, 1700.0));
        open_modal(&mut screen, "Providers");
        screen
    }

    fn warned(screen: &Harness<'static, Screen>) -> bool {
        screen.query_by_label(WARNING).is_some()
    }

    /// Opens Advanced if it is folded, and types `text` after what the account holds.
    fn type_account(screen: &mut Harness<'static, Screen>, text: &str) {
        if screen.query_by_label("Keyring account").is_none() {
            screen.get_by_label("Advanced").click();
            screen.run_steps(4);
        }
        screen
            .get_by_role_and_label(Role::TextInput, "Keyring account")
            .focus();
        screen.run_steps(2);
        screen
            .get_by_role_and_label(Role::TextInput, "Keyring account")
            .type_text(text);
        screen.run_steps(4);
    }

    // Given: another provider keeps its key under an account
    // When: a new provider is added, and the same account is typed under Advanced
    // Then: the warning is under the open Keyring account, and goes once the account is free
    #[test]
    fn a_new_provider_on_a_used_keyring_account_is_warned() {
        let mut screen = loaded_with_stored_accounts();
        add_provider(&mut screen, "Custom");
        screen.run_steps(2);
        assert!(!warned(&screen), "an account the core names is no one's");
        type_account(&mut screen, "openai-compat");
        assert!(warned(&screen));
        type_account(&mut screen, "-2");
        assert!(!warned(&screen));
    }

    // Given: a new provider warned about its keyring account, with its base URL filled in
    // When: Save is pressed with the warning on screen
    // Then: the warning stays and the save command is sent for the shared service and account
    #[test]
    fn a_warned_provider_can_still_be_saved() {
        let mut screen = loaded_with_stored_accounts();
        add_provider(&mut screen, "Custom");
        screen.run_steps(2);
        type_account(&mut screen, "openai-compat");
        screen
            .get_by_role_and_label(Role::TextInput, "Base URL")
            .focus();
        screen.run_steps(2);
        screen
            .get_by_role_and_label(Role::TextInput, "Base URL")
            .type_text("https://llm.example.invalid/v1");
        screen.run_steps(2);
        assert!(warned(&screen));
        screen.get_by_label("Save").click();
        assert!(warned(&screen));
        let sent = asked(&mut screen);
        assert_eq!(sent.len(), 1, "the warning does not block the save");
        let ProviderInput::OpenaiCompatible { credential, .. } = provider_save(&sent[0]).provider
        else {
            panic!("an OpenAI-compatible provider was expected");
        };
        assert_eq!(
            credential,
            CredentialRef::Keyring {
                service: "evorch".into(),
                account: "openai-compat".into()
            }
        );
    }

    // Given: new providers of the login kinds, whose account is always on screen
    // When: another provider already holds their starting account
    // Then: the warning is under the account field, with no Advanced fold
    #[test]
    fn a_new_login_provider_on_a_used_account_is_warned_under_the_account() {
        for (title, label) in [("Codex", "Account"), ("Cursor", "Credential account")] {
            let mut screen = loaded_with_stored_accounts();
            add_provider(&mut screen, title);
            screen.run_steps(2);
            assert!(warned(&screen), "{title}");
            screen.get_by_role_and_label(Role::TextInput, label);
            assert!(screen.query_by_label("Advanced").is_none());
        }
    }

    // Given: a new provider whose account no other provider uses
    // When: it is drawn
    // Then: there is no warning and Advanced stays folded
    #[test]
    fn a_new_provider_on_a_free_account_is_not_warned() {
        let mut screen = loaded('a');
        open_modal(&mut screen, "Providers");
        add_provider(&mut screen, "Custom");
        screen.run_steps(2);
        assert!(!warned(&screen));
        assert!(screen.query_by_label("Keyring account").is_none());
    }

    // Given: a provider with a stored credential, and a login provider
    // When: each is duplicated, which copies its service and account
    // Then: Advanced opens by itself with the warning for the first, and the second is warned
    //       under its account
    #[test]
    fn a_duplicate_shares_the_account_and_is_warned() {
        let mut screen = loaded_with_stored_accounts();
        select_provider(&mut screen, "work");
        screen.get_by_label("Duplicate provider").click();
        screen.run_steps(4);
        assert!(warned(&screen));
        let account = screen.get_by_role_and_label(Role::TextInput, "Keyring account");
        assert_eq!(account.value().unwrap_or_default(), "openai-compat");
        if let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") {
            let mut path = std::path::PathBuf::from(path);
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            path.set_file_name(format!("{stem}-keyring-duplicate.png"));
            crate::theme::install(&screen.ctx);
            screen.run_steps(4);
            screen.render().unwrap().save(path).unwrap();
        }

        let mut screen = loaded_with_stored_accounts();
        screen.get_by_role_and_label(Role::Button, "shared").click();
        screen.run_steps(4);
        assert!(!warned(&screen));
        screen.get_by_label("Duplicate provider").click();
        screen.run_steps(4);
        assert!(warned(&screen));
        let account = screen.get_by_role_and_label(Role::TextInput, "Account");
        assert_eq!(account.value().unwrap_or_default(), "shared-login");
    }

    // Given: a provider that is saved and uses the account itself
    // When: it is opened for editing
    // Then: it is not warned about its own account, even with Advanced open
    #[test]
    fn editing_a_saved_provider_is_never_warned() {
        let mut screen = loaded_with_stored_accounts();
        select_provider(&mut screen, "work");
        screen.get_by_label("Advanced").click();
        screen.run_steps(4);
        screen.get_by_role_and_label(Role::TextInput, "Keyring account");
        assert!(!warned(&screen));
    }
}

// Given: the Features modal on a view whose Thread cleanup archives closed lanes after 1 day
// When: nothing is touched, then the closed-lane switch is turned off and saved
// Then: the untouched draft changes nothing, and the save sends the Thread cleanup section with
//       only the closed-lane days at 0
#[test]
fn switching_off_archiving_of_closed_lanes_saves_only_that_value() {
    let mut screen = features_loaded();
    screen
        .get_by_role_and_label(Role::CheckBox, "Archive closed lanes")
        .scroll_to_me();
    screen.run_steps(6);
    screen
        .get_by_role_and_label(Role::CheckBox, "Archive closed lanes")
        .click();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let SettingsCommand::SaveFeatureSettings(save) = settings_command(&sent[0]) else {
        panic!("a feature save was expected");
    };
    let cleanup = save.changes.thread_cleanup.expect("the cleanup section");
    assert_eq!(cleanup.closed_lane_archive_after_days, 0);
    assert_eq!(cleanup.auto_archive_after_days, 0);
    assert_eq!(cleanup.archived_delete_after_days, 0);
    assert!(save.changes.pull_requests.is_none());
}

// Given: a whole-file save whose file was written but whose apply failed
// When: its end reaches the screen
// Then: the draft is the saved file (nothing left to save, no stale conflict), and the status says
//       the apply failed
#[test]
fn a_document_save_whose_apply_failed_is_kept_as_saved() {
    let mut screen = loaded('a');
    type_into_document(&mut screen, "# edited\n");
    screen.get_by_label("Save file").click();
    let sent = asked(&mut screen);
    let SettingsCommand::SaveDocument(save) = settings_command(&sent[0]).clone() else {
        panic!("a document save was expected");
    };
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(view(
            &save.operation_id,
            SettingsOperationKind::SaveDocument,
            OperationState::Pending,
        )),
    );
    let mut ended = view(
        &save.operation_id,
        SettingsOperationKind::SaveDocument,
        OperationState::Failed {
            code: ErrorCode::Internal,
        },
    );
    ended.revision = Some(revision('b'));
    ended.message = Some("the project did not load".into());
    screen.state_mut().feature.event(&completed(ended));
    screen.run_steps(4);

    assert!(shown(
        &screen,
        "Saved, but applying it to the running core failed: the project did not load"
    ));
    assert!(
        screen
            .get_by_label("Save file")
            .accesskit_node()
            .is_disabled(),
        "the edit is the saved file: nothing is left to save"
    );
}
