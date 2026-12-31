//! A new Codex provider signs in with ChatGPT before it is saved: the core keeps the sign-in for
//! the Add form, and the save takes it under an account of the core's own.
use super::managed::{
    answer_login_read, capture_themed, fetched_models, login_ended, settings_op, settings_op_ended,
    settings_op_reply, start_login_of,
};
use super::*;
use crate::core_client::features::settings::tests::provider_templates;
use workbench_protocol::limits::MAX_NAME_BYTES;
use workbench_protocol::namespaces::settings::{
    ProviderInput, SaveProvider, SettingsCommand, SettingsOperationKind,
};

const ADDED_ON_SAVE: &str = "The provider is added when you press Save.";
const SIGNED_IN: &str = "Signed in · not saved yet";
const TEMPLATE_MODEL: &str = "gpt-5-codex";
const TAKEN: &str = "Another provider already uses this keyring account.";

/// A saved Codex provider that holds the keychain account a new one would start on.
fn saved_codex() -> ProviderView {
    provider("codex-old", ProviderKind::OpenaiCodex, keyring("codex"))
}

/// The Add form of a Codex provider, with the template the core offers: it has no address.
fn add_codex() -> Harness<'static, Screen> {
    let mut templates = provider_templates();
    for template in &mut templates {
        if template.kind == ProviderKind::OpenaiCodex {
            template.base_url.clear();
        }
    }
    let mut saved = providers();
    saved.push(saved_codex());
    let mut screen = opened_with(
        SettingsFeature::file_read(),
        saved,
        status_reply(),
        templates,
    );
    screen.get_by_label("Add").click();
    screen.run();
    screen.get_by_role_and_label(Role::Button, "Codex").click();
    screen.run_steps(4);
    screen
}

fn has(screen: &Harness<'static, Screen>, label: &str) -> bool {
    screen.query_all_by_label(label).next().is_some()
}

fn account_field(screen: &Harness<'static, Screen>) -> bool {
    screen
        .query_by_role_and_label(Role::TextInput, "Account")
        .is_some()
}

fn type_account(screen: &mut Harness<'static, Screen>, text: &str) {
    screen
        .get_by_role_and_label(Role::TextInput, "Account")
        .focus();
    screen.run_steps(4);
    screen.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    screen.key_press(egui::Key::Backspace);
    screen.run_steps(4);
    if !text.is_empty() {
        screen
            .get_by_role_and_label(Role::TextInput, "Account")
            .type_text(text);
        screen.run_steps(4);
    }
    let field = screen.get_by_role_and_label(Role::TextInput, "Account");
    assert_eq!(field.value().unwrap_or_default(), text);
}

fn codex_login_view(id: &OperationId, name: &str) -> LoginView {
    LoginView {
        profile: name.into(),
        method: LoginMethod::Codex,
        ..login_view(id, LoginPhase::Waiting, true)
    }
}

/// Presses the button of the Add form and answers as the core does: the login waits for the
/// browser. Returns what was sent.
fn start_sign_in(screen: &mut Harness<'static, Screen>) -> StartLogin {
    screen.get_by_label("Continue with ChatGPT").click();
    let sent = sent_commands(screen);
    assert_eq!(sent.len(), 1, "only the login start is sent");
    let start = start_login_of(&sent[0]);
    answer(
        screen,
        sent[0].tag,
        operation_reply(op_view(
            &start.operation_id,
            AuthOperationKind::Login,
            OperationState::Pending,
        )),
    );
    let queries = asked(screen);
    answer_login_read(
        screen,
        &queries,
        codex_login_view(&start.operation_id, &start.profile),
    );
    start
}

fn sign_in(screen: &mut Harness<'static, Screen>, start: &StartLogin) {
    login_ended(screen, &start.operation_id, OperationState::Ready, None);
    let fetch = fetched_models(screen, &["gpt-account-model"]);
    assert_eq!(fetch.sign_in.as_ref(), Some(&start.operation_id));
    assert!(fetch.draft.is_none(), "no key and no address is sent");
}

fn press_save(screen: &mut Harness<'static, Screen>) -> (FeatureAction, SaveProvider) {
    screen.get_by_label("Save").click();
    let mut sent = sent_commands(screen);
    assert_eq!(sent.len(), 1, "only the save is sent");
    let save = save_provider_of(&sent[0]);
    Command::Settings(SettingsCommand::SaveProvider(Box::new(save.clone())))
        .validate()
        .expect("the protocol takes the save");
    (sent.remove(0), save)
}

fn codex_names(input: &ProviderInput) -> (&str, &str, &str) {
    let ProviderInput::Codex {
        name,
        account,
        base_url,
        ..
    } = input
    else {
        panic!("a Codex provider was expected: {input:?}");
    };
    (name, account, base_url)
}

// Given: the Add menu's Codex, whose template has no address
// When: its form opens and Continue with ChatGPT is pressed
// Then: the button works before any save and says the provider is added on Save; the template
//       models and the Account field are there; the login start carries the form as a draft the
//       protocol takes, and the panel waits for the browser
#[test]
fn a_new_codex_provider_continues_with_chatgpt_before_it_is_saved() {
    let mut screen = add_codex();
    screen.get_by_label("Not signed in");
    screen.get_by_label(ADDED_ON_SAVE);
    assert!(!is_disabled(&screen, "Continue with ChatGPT"));
    assert!(screen.query_by_label("Save the provider first").is_none());
    assert!(screen.query_by_label("Save & sign in").is_none());
    assert!(account_field(&screen));
    screen.get_by_label(TAKEN);
    assert!(has(&screen, TEMPLATE_MODEL));
    assert!(
        screen
            .query_by_label("Sign in to list the models.")
            .is_none()
    );
    assert!(is_disabled(&screen, "Fetch models"));
    capture_themed(&mut screen, "codex-add-a-not-signed-in");

    let start = start_sign_in(&mut screen);
    Command::Auth(AuthCommand::StartLogin(start.clone()))
        .validate()
        .expect("the protocol takes the draft start");
    let draft = start.draft.as_deref().expect("the form is sent as a draft");
    let (name, account, base_url) = codex_names(draft);
    assert_eq!((name, account, base_url), ("codex", "codex", ""));
    assert_eq!(start.profile, "codex");
    screen.get_by_label(
        "In the browser, sign in, choose the workspace, and allow evorch to use your ChatGPT plan.",
    );
    screen.get_by_label("Cancel sign-in");
    assert!(is_disabled(&screen, "Continue with ChatGPT"));
    assert!(is_disabled(&screen, "Save"));
    capture_themed(&mut screen, "codex-add-b-waiting-for-the-browser");
}

// Given: a new Codex form whose hidden-to-be Account field holds nothing, or more than the
//        protocol takes
// When: it signs in and is saved
// Then: the field is gone, the save names the sign-in and sends the provider name as the account,
//       and no sign-in button asks to save and sign in while the saved provider is awaited
#[test]
fn a_signed_in_codex_form_saves_its_name_as_the_account() {
    for typed in ["", &"a".repeat(MAX_NAME_BYTES + 1)] {
        let mut screen = add_codex();
        type_account(&mut screen, typed);
        let start = start_sign_in(&mut screen);
        Command::Auth(AuthCommand::StartLogin(start.clone()))
            .validate()
            .expect("the protocol takes the draft start");
        sign_in(&mut screen, &start);
        screen.get_by_label(SIGNED_IN);
        screen.get_by_label("Kept until you save. Discard drops this sign-in.");
        screen.get_by_label("Continue with ChatGPT");
        assert!(screen.query_by_label("Sign in again").is_none());
        assert!(!account_field(&screen), "the core picks the account");
        assert!(screen.query_by_label(TAKEN).is_none());
        assert!(has(&screen, TEMPLATE_MODEL), "the template models stay");
        capture_themed(&mut screen, "codex-add-c-signed-in");

        let (sent, save) = press_save(&mut screen);
        assert_eq!(save.sign_in.as_ref(), Some(&start.operation_id));
        assert!(save.original_name.is_none());
        assert!(save.api_key.is_none() && save.management_key.is_none());
        let (name, account, _) = codex_names(&save.provider);
        assert_eq!((name, account), ("codex", "codex"));

        answer(
            &mut screen,
            sent.tag,
            settings_op_reply(settings_view(&save.operation_id, OperationState::Pending)),
        );
        settings_op_ended(
            &mut screen,
            settings_op(
                &save.operation_id,
                SettingsOperationKind::SaveProvider,
                OperationState::Ready,
                None,
            ),
        );
        screen.run_steps(4);
        assert!(screen.query_by_label("Save & sign in").is_none());
        assert!(is_disabled(&screen, "Continue with ChatGPT"));
    }
}

// Given: a Codex sign-in of the form that the core may already keep, its end not yet seen
// When: Cancel sign-in is pressed and the successful end arrives afterwards
// Then: the core is told to drop it and the form stays not signed in: no model is fetched, nothing
//       is said, and the save names no sign-in
#[test]
fn a_cancelled_codex_sign_in_is_not_revived_by_a_late_success() {
    let mut screen = add_codex();
    let start = start_sign_in(&mut screen);
    screen.get_by_label("Cancel sign-in").click();
    let sent = sent_commands(&mut screen);
    assert_eq!(sent.len(), 1);
    let AuthCommand::CancelLogin(cancel) = auth_command(&sent[0]) else {
        panic!("a cancel was expected");
    };
    assert_eq!(cancel.login_id, start.operation_id);

    login_ended(
        &mut screen,
        &start.operation_id,
        OperationState::Ready,
        None,
    );
    screen.get_by_label("Not signed in");
    assert!(screen.query_by_label(SIGNED_IN).is_none());
    assert!(screen.query_by_label("Signed in.").is_none());
    assert!(screen.query_by_label("Cancel sign-in").is_none());
    assert!(account_field(&screen));
    assert!(!is_disabled(&screen, "Continue with ChatGPT"));
    assert!(
        sent_commands(&mut screen).iter().all(|a| !matches!(
            command_of(a),
            Command::Settings(SettingsCommand::FetchProviderModels(_))
        )),
        "nothing is fetched for a cancelled sign-in"
    );
    let (_, save) = press_save(&mut screen);
    assert!(save.sign_in.is_none());
}

// Given: a saved Codex provider
// When: it is looked at, and then duplicated
// Then: both keep the Account field (the copy warned that it shares the account) and the models
//       of the provider
#[test]
fn a_saved_and_a_duplicated_codex_provider_keep_their_account_field() {
    let mut screen = opened(
        SettingsFeature::file_read(),
        vec![saved_codex()],
        status_reply(),
    );
    assert!(account_field(&screen));
    assert!(screen.query_by_label(ADDED_ON_SAVE).is_none());
    screen.get_by_label("Continue with ChatGPT");

    screen.get_by_label("Duplicate provider").click();
    screen.run_steps(4);
    assert!(account_field(&screen));
    screen.get_by_label(TAKEN);
    assert!(has(&screen, "m"), "the models of the source stay");
    screen.get_by_label(ADDED_ON_SAVE);
    assert!(!is_disabled(&screen, "Continue with ChatGPT"));
}
