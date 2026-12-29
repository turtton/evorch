//! A new API key provider: its key is typed into the form, the models are fetched before the
//! save with that key, and the save sends the key with the provider.

use super::*;
use workbench_protocol::namespaces::settings::{
    FetchProviderModels, ProviderInput, ProviderModelCandidates,
};

const URL: &str = "https://llm.example.invalid/v1";
const KEY: &str = "test-draft-key-1";

fn settings_screen() -> Harness<'static, Screen> {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    screen
}

fn type_text(screen: &mut Harness<'static, Screen>, label: &str, text: &str) {
    screen
        .get_by_role_and_label(Role::TextInput, label)
        .scroll_to_me();
    screen.run_steps(4);
    screen.get_by_role_and_label(Role::TextInput, label).focus();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::TextInput, label)
        .type_text(text);
    screen.run_steps(4);
}

/// A new Custom form with `URL` and, when `key` is given, that key typed.
fn custom(key: Option<&str>) -> Harness<'static, Screen> {
    let mut screen = settings_screen();
    add_provider(&mut screen, "Custom");
    type_text(&mut screen, "Base URL", URL);
    if let Some(key) = key {
        type_api_key(&mut screen, key);
    }
    screen
}

fn fetch_disabled(screen: &Harness<'static, Screen>) -> bool {
    screen
        .get_by_label("Fetch models")
        .accesskit_node()
        .is_disabled()
}

fn form_key_is_empty(screen: &mut Harness<'static, Screen>) -> bool {
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .and_then(|feature| feature.form.as_ref())
        .is_some_and(|form| form.api_key.is_empty())
}

/// Presses Fetch models of a form that is not saved and answers the command as pending.
fn start_draft_fetch(screen: &mut Harness<'static, Screen>) -> FetchProviderModels {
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

/// Ends the fetch and answers the read of its result when the form still asks for one.
fn finish_late(
    screen: &mut Harness<'static, Screen>,
    fetch: &FetchProviderModels,
    found: ProviderModelCandidates,
) {
    screen.state_mut().feature.event(&completed(view(
        &fetch.operation_id,
        SettingsOperationKind::FetchProviderModels,
        OperationState::Ready,
    )));
    for read in settings_asked(screen) {
        if matches!(
            query_of_or_none(&read),
            Some(Query::Settings(SettingsQuery::GetProviderModels { .. }))
        ) {
            answer(
                screen,
                read.tag,
                FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
                    found.clone(),
                )))),
            );
        }
    }
    screen.run_steps(4);
}

fn found(fetch: &FetchProviderModels, models: &[&str]) -> ProviderModelCandidates {
    candidates(&fetch.operation_id, models, false)
}

fn sent_save(screen: &mut Harness<'static, Screen>) -> Vec<SaveProvider> {
    settings_asked(screen)
        .iter()
        .filter(|action| matches!(settings_command(action), SettingsCommand::SaveProvider(_)))
        .map(provider_save)
        .collect()
}

fn available(screen: &Harness<'static, Screen>) -> bool {
    screen
        .query_all_by_label_contains("1 available")
        .next()
        .is_some()
}

// Given: a new Custom form with its address and no key
// When: the key is typed, the models are fetched, one is picked and the form is saved
// Then: Fetch models waits for the key, then asks the core with the typed key and the form's
//       provider before anything is saved, and the save sends the key with an empty account
#[test]
fn a_typed_key_fetches_models_before_the_save_and_is_saved_with_the_provider() {
    let mut screen = custom(None);
    assert!(fetch_disabled(&screen), "no key, no fetch");
    type_api_key(&mut screen, KEY);
    assert!(!fetch_disabled(&screen));
    capture_themed(&mut screen, "draft-key-typed");

    let fetch = start_draft_fetch(&mut screen);
    assert_eq!(fetch.expected_revision, revision('a'));
    assert_eq!(fetch.provider, "openai-compat");
    let draft = fetch.draft.clone().expect("a draft fetch");
    assert_eq!(draft.api_key.expose(), KEY);
    let ProviderInput::OpenaiCompatible {
        base_url,
        credential,
        models,
        default_model,
        ..
    } = draft.input
    else {
        panic!("an OpenAI-compatible draft was expected");
    };
    assert_eq!(base_url, URL);
    assert_eq!(
        credential,
        CredentialRef::Keyring {
            service: "evorch".into(),
            account: String::new()
        }
    );
    assert!(models.is_empty() && default_model.is_empty());

    finish_fetch(&mut screen, &fetch, found(&fetch, &["alpha", "beta"]));
    capture_themed(&mut screen, "draft-key-fetched");
    assert!(
        screen
            .query_all_by_label_contains("2 available")
            .next()
            .is_some()
    );
    screen.get_by_label("alpha").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("alpha").click();
    screen.run_steps(2);
    screen.get_by_label("Add selected (1)").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Add selected (1)").click();
    screen.run_steps(4);

    screen.get_by_label("Save").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let saves = sent_save(&mut screen);
    assert_eq!(saves.len(), 1);
    let save = &saves[0];
    assert_eq!(save.original_name, None);
    assert_eq!(save.api_key.as_ref().map(|key| key.expose()), Some(KEY));
    let ProviderInput::OpenaiCompatible {
        credential,
        default_model,
        ..
    } = &save.provider
    else {
        panic!("an OpenAI-compatible input was expected");
    };
    assert_eq!(default_model, "alpha");
    assert_eq!(
        credential,
        &CredentialRef::Keyring {
            service: "evorch".into(),
            account: String::new()
        }
    );
}

// Given: a new form with an address
// When: it is saved with no key, a blank key, and a key without any fetch or picked model
// Then: the first two send nothing and say the key is missing, the last one is sent: the model
//       choice is not made a step of the save
#[test]
fn a_save_needs_a_key_that_is_not_blank_and_nothing_else_of_the_fetch() {
    let mut screen = custom(None);
    screen.get_by_label("Save").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    assert!(sent_save(&mut screen).is_empty());
    screen.run_steps(2);
    screen.get_by_label("Enter the API key.");

    type_api_key(&mut screen, "   ");
    screen.get_by_label("Save").click();
    assert!(sent_save(&mut screen).is_empty());
    assert!(fetch_disabled(&screen), "a blank key does not fetch");

    type_api_key(&mut screen, KEY);
    screen.get_by_label("Save").click();
    let saves = sent_save(&mut screen);
    assert_eq!(saves.len(), 1);
    assert_eq!(
        saves[0].api_key.as_ref().map(|key| key.expose()),
        Some("   test-draft-key-1")
    );
}

// Given: a fetch for a form, running or shown
// When: the key, the address, the API format or the credential changes, and its answer arrives
// Then: what was shown is gone, the late answer is not shown, and the same form's answer is
#[test]
fn a_fetch_result_is_shown_only_for_the_form_it_was_asked_for() {
    // The key.
    let mut screen = custom(Some(KEY));
    let fetch = start_draft_fetch(&mut screen);
    type_api_key(&mut screen, "-2");
    finish_late(&mut screen, &fetch, found(&fetch, &["alpha"]));
    assert!(!available(&screen), "an answer for another key");

    // The address, while the answer is shown.
    let mut screen = custom(Some(KEY));
    let fetch = start_draft_fetch(&mut screen);
    finish_fetch(&mut screen, &fetch, found(&fetch, &["alpha"]));
    assert!(available(&screen));
    type_text(&mut screen, "Base URL", "x");
    assert!(!available(&screen), "the address changed");

    // The API format.
    let mut screen = custom(Some(KEY));
    let fetch = start_draft_fetch(&mut screen);
    screen
        .get_by_role_and_label(Role::Button, "Anthropic API compatible")
        .click();
    screen.run_steps(4);
    finish_late(&mut screen, &fetch, found(&fetch, &["alpha"]));
    assert!(!available(&screen), "the format changed");

    // The credential: an environment variable is read after the save.
    let mut screen = custom(Some(KEY));
    let fetch = start_draft_fetch(&mut screen);
    screen
        .get_by_role_and_label(Role::Button, "Env var")
        .click();
    screen.run_steps(4);
    finish_late(&mut screen, &fetch, found(&fetch, &["alpha"]));
    assert!(!available(&screen), "the credential mode changed");
    assert!(fetch_disabled(&screen));
    assert!(
        form_key_is_empty(&mut screen),
        "the key does not outlive its mode"
    );

    // An account the person names: the key field goes and a fetch waits for the save.
    let mut screen = custom(Some(KEY));
    let fetch = start_draft_fetch(&mut screen);
    screen.get_by_label("Advanced").click();
    screen.run_steps(4);
    type_text(&mut screen, "Keyring account", "mine");
    finish_late(&mut screen, &fetch, found(&fetch, &["alpha"]));
    assert!(!available(&screen), "the account was named");
    assert!(fetch_disabled(&screen));
    assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 0);
    screen.get_by_label_contains("Save to add an API key");
}

// Given: a new form whose account the person names
// When: it is saved
// Then: no key goes with it, as before: the key is added after the save
#[test]
fn a_named_account_is_saved_without_a_key() {
    let mut screen = custom(Some(KEY));
    screen.get_by_label("Advanced").click();
    screen.run_steps(4);
    type_text(&mut screen, "Keyring account", "mine");
    screen.get_by_label("Save").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let saves = sent_save(&mut screen);
    assert_eq!(saves.len(), 1);
    assert!(saves[0].api_key.is_none());
    let ProviderInput::OpenaiCompatible { credential, .. } = &saves[0].provider else {
        panic!("an OpenAI-compatible input was expected");
    };
    assert_eq!(
        credential,
        &CredentialRef::Keyring {
            service: "evorch".into(),
            account: "mine".into()
        }
    );
}

// Given: a typed key and a refused save
// When: the core says the account name is taken, and then the form is discarded
// Then: the key and the form stay after the refusal and are gone after the discard
#[test]
fn a_conflict_keeps_the_key_and_a_discard_drops_it() {
    let mut screen = custom(Some(KEY));
    screen.get_by_label("Save").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let sent = settings_asked(&mut screen);
    assert_eq!(sent.len(), 1);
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
    let mut refused = view(
        &save.operation_id,
        SettingsOperationKind::SaveProvider,
        OperationState::Failed {
            code: ErrorCode::Conflict,
        },
    );
    refused.message = Some("Save again.".into());
    screen.state_mut().feature.event(&completed(refused));
    screen.run_steps(4);
    assert!(
        !form_key_is_empty(&mut screen),
        "the key is kept to save again"
    );
    assert!(!fetch_disabled(&screen));

    screen.get_by_label("Discard").click();
    screen.run_steps(4);
    assert!(
        screen
            .state_mut()
            .feature
            .as_settings_mut()
            .and_then(|feature| feature.form.as_ref())
            .is_none_or(|form| form.api_key.is_empty()),
        "a discarded form keeps no key"
    );
}

// Given: a typed key, and the form switched to a named account and back
// When: undo is pressed in the key field
// Then: the key the field held is not restored
#[test]
fn a_dropped_key_is_not_restored_by_undo() {
    let mut screen = custom(Some(KEY));
    screen.get_by_label("Advanced").click();
    screen.run_steps(4);
    type_text(&mut screen, "Keyring account", "mine");
    assert!(
        form_key_is_empty(&mut screen),
        "naming the account drops the key"
    );

    let account = screen.get_by_role_and_label(Role::TextInput, "Keyring account");
    account.focus();
    screen.run_steps(2);
    screen.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    screen.run_steps(2);
    screen.key_press(egui::Key::Backspace);
    screen.run_steps(4);
    assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 1);

    screen.get_by_role(Role::PasswordInput).focus();
    screen.run_steps(4);
    screen.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Z);
    screen.run_steps(4);
    assert!(form_key_is_empty(&mut screen), "undo gave the key back");
}

// Given: the Add menu
// When: Custom, with each API format, and OpenAI are added and fetched
// Then: the draft input is the type the menu entry stands for, and OpenAI has a fixed address
#[test]
fn the_menu_entries_stand_for_their_input_types() {
    let mut screen = custom(Some(KEY));
    let fetch = start_draft_fetch(&mut screen);
    assert!(matches!(
        fetch.draft.map(|draft| draft.input),
        Some(ProviderInput::OpenaiCompatible { .. })
    ));
}

#[test]
fn custom_with_the_anthropic_format_is_an_anthropic_input() {
    let mut screen = custom(None);
    screen
        .get_by_role_and_label(Role::Button, "Anthropic API compatible")
        .click();
    screen.run_steps(4);
    type_api_key(&mut screen, KEY);
    let fetch = start_draft_fetch(&mut screen);
    let Some(ProviderInput::Anthropic { base_url, .. }) = fetch.draft.map(|draft| draft.input)
    else {
        panic!("an Anthropic-compatible draft was expected");
    };
    assert_eq!(base_url, URL);
}

#[test]
fn the_openai_entry_is_an_openai_input_with_a_fixed_address() {
    let mut screen = settings_screen();
    screen.get_by_label("Add").click();
    screen.run_steps(4);
    capture_themed(&mut screen, "add-menu");
    screen.get_by_label("Add").click();
    screen.run_steps(4);
    add_provider(&mut screen, "OpenAI");
    type_api_key(&mut screen, KEY);
    capture_themed(&mut screen, "openai-form");
    let fetch = start_draft_fetch(&mut screen);
    let Some(ProviderInput::Openai { base_url, .. }) = fetch.draft.map(|draft| draft.input) else {
        panic!("an OpenAI draft was expected");
    };
    assert_eq!(base_url, "https://api.openai.com/v1");
    assert!(
        screen
            .get_by_role_and_label(Role::TextInput, "Base URL")
            .accesskit_node()
            .is_disabled()
            || screen
                .query_all_by_value("https://api.openai.com/v1")
                .count()
                > 0
    );
}

// Given: a new API key form and a saved one
// When: both are drawn
// Then: the new form starts with CONNECTION above ACCOUNT; the saved one keeps ACCOUNT first
#[test]
fn only_a_new_form_puts_the_connection_above_the_account() {
    let screen = custom(None);
    let connection = screen.get_by_label("CONNECTION").rect().min.y;
    let account = screen.get_by_label("ACCOUNT").rect().min.y;
    assert!(connection < account);

    let mut screen = settings_screen();
    select_provider(&mut screen, "local");
    let connection = screen.get_by_label("CONNECTION").rect().min.y;
    let account = screen.get_by_label("ACCOUNT").rect().min.y;
    assert!(account < connection);
}

// Given: a saved OpenAI provider with an address of its own, and a Claude API one of another
//        endpoint
// When: the form of each is made and turned into an input
// Then: the OpenAI address and credential are kept and no key goes with them, and the other
//       endpoint is a Custom provider that speaks the Anthropic API
#[test]
fn saved_openai_and_claude_api_providers_keep_their_address_and_credential() {
    let mut openai = provider("work-openai");
    openai.kind = ProviderKind::Openai;
    openai.base_url = "https://proxy.example.invalid/v1".into();
    openai.credential = CredentialRef::Keyring {
        service: "evorch".into(),
        account: "oa".into(),
    };
    let mut claude = provider("proxy-claude");
    claude.kind = ProviderKind::Anthropic;
    claude.base_url = "https://claude.example.invalid/v1".into();
    claude.credential = CredentialRef::Env {
        var: "CLAUDE_KEY".into(),
    };
    let form = ProviderForm::from_view(&openai).unwrap();
    assert_eq!(form.kind, FormKind::Openai);
    assert_eq!(form.base_url, "https://proxy.example.invalid/v1");
    assert!(!form.fresh);
    let input = form.to_input().unwrap();
    let ProviderInput::Openai {
        base_url,
        credential,
        ..
    } = input
    else {
        panic!("an OpenAI input was expected");
    };
    assert_eq!(base_url, "https://proxy.example.invalid/v1");
    assert_eq!(
        credential,
        CredentialRef::Keyring {
            service: "evorch".into(),
            account: "oa".into()
        }
    );
    assert!(form.key_to_save().is_none());

    let form = ProviderForm::from_view(&claude).unwrap();
    assert_eq!(form.kind, FormKind::Custom);
    assert_eq!(form.api_format, ApiFormat::Anthropic);
    assert!(matches!(
        form.to_input(),
        Ok(ProviderInput::Anthropic { base_url, .. }) if base_url == "https://claude.example.invalid/v1"
    ));

    claude.base_url = "https://api.anthropic.com/v1".into();
    assert_eq!(
        ProviderForm::from_view(&claude).unwrap().kind,
        FormKind::ClaudeApi
    );
}

fn screen_with_saved_openai() -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    let mut openai = provider("work-openai");
    openai.kind = ProviderKind::Openai;
    openai.base_url = "https://proxy.example.invalid/v1".into();
    openai.credential = CredentialRef::Keyring {
        service: "evorch".into(),
        account: "oa".into(),
    };
    let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(mut snapshot)))) =
        snapshot('a', 'a')
    else {
        unreachable!()
    };
    snapshot.providers = vec![openai];
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(snapshot)))),
    );
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    select_provider(&mut screen, "work-openai");
    screen
}

fn assert_kept(save: &SaveProvider) {
    assert!(
        save.api_key.is_none(),
        "no key goes with a saved credential"
    );
    let ProviderInput::Openai {
        base_url,
        credential,
        ..
    } = &save.provider
    else {
        panic!("an OpenAI input was expected");
    };
    assert_eq!(base_url, "https://proxy.example.invalid/v1");
    assert_eq!(
        credential,
        &CredentialRef::Keyring {
            service: "evorch".into(),
            account: "oa".into()
        }
    );
}

// Given: a saved OpenAI provider with an address and a stored credential of its own
// When: it is edited and saved, and then duplicated and saved
// Then: both saves send the provider's address and credential reference and no key, and the
//       edit names the provider it changes
#[test]
fn editing_or_duplicating_a_saved_openai_provider_keeps_its_address_and_credential() {
    let mut screen = screen_with_saved_openai();
    edit_provider(&mut screen);
    screen.get_by_label("Save").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let saves = sent_save(&mut screen);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0].original_name.as_deref(), Some("work-openai"));
    assert_kept(&saves[0]);

    let mut screen = screen_with_saved_openai();
    screen.get_by_label("Duplicate provider").click();
    screen.run_steps(4);
    assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 0);
    screen.get_by_label("Save").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let saves = sent_save(&mut screen);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0].original_name, None);
    assert_kept(&saves[0]);
}
