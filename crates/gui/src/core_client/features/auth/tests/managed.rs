//! A Claude provider on the Agent SDK: its Add form signs in before it is saved (the core keeps the
//! sign-in for the form, and the save takes it), and a saved one shows no keychain at all.
use super::*;
use workbench_protocol::namespaces::auth::{SdkProblem, SdkSlotSource, SdkSlotView};
use workbench_protocol::namespaces::settings::{
    FetchProviderModels, ProviderInput, ProviderModelCandidates, SettingsCommand, SettingsEvent,
    SettingsOperationKind, SettingsOperationView, SettingsResult,
};

/// Saves the frame to `EVORCH_CORE_CLIENT_CAPTURE` for a person to look at, when it is set.
pub(super) fn capture_themed(screen: &mut Harness<'static, Screen>, name: &str) {
    if std::env::var_os("EVORCH_CORE_CLIENT_CAPTURE").is_none() {
        return;
    }
    crate::theme::install(&screen.ctx);
    screen.set_size(egui::vec2(900.0, 1300.0));
    screen.run_steps(4);
    crate::core_client::features::execution::tests::capture(screen, name);
}

const CLAUDE_MODELS: [&str; 2] = ["claude-opus-5-5", "claude-sonnet-5-5"];

/// The Add form of a Claude provider, over the three providers of [`loaded`].
fn add_claude() -> Harness<'static, Screen> {
    let mut screen = loaded();
    screen.get_by_label("Add").click();
    screen.run();
    screen.get_by_role_and_label(Role::Button, "Claude").click();
    screen.run_steps(4);
    screen
}

fn sdk_login_view(
    id: &OperationId,
    name: &str,
    phase: LoginPhase,
    accepts_input: bool,
) -> LoginView {
    LoginView {
        login_id: id.clone(),
        profile: name.into(),
        method: LoginMethod::ClaudeAgentSdk,
        phase,
        authorize_url: (phase == LoginPhase::Waiting)
            .then(|| "https://claude.example.invalid/oauth/authorize?state=s".into()),
        accepts_input,
    }
}

pub(super) fn start_login_of(action: &FeatureAction) -> StartLogin {
    let AuthCommand::StartLogin(start) = auth_command(action).clone() else {
        panic!("a login start was expected");
    };
    start
}

/// The login read among `queries`, answered with `view`.
pub(super) fn answer_login_read(
    screen: &mut Harness<'static, Screen>,
    queries: &[FeatureAction],
    view: LoginView,
) {
    let login = queries
        .iter()
        .find(|a| {
            matches!(
                &a.request,
                FeatureRequest::Query(Query::Auth(AuthQuery::GetLogin { .. }))
            )
        })
        .expect("the login is read");
    answer(screen, login.tag, login_reply(view));
    screen.run_steps(4);
}

/// Presses Sign in on the Add form and answers as the core does: the login is being made, and
/// it waits for the code. Returns what was sent.
fn start_draft_sign_in(screen: &mut Harness<'static, Screen>) -> StartLogin {
    screen.get_by_label("Sign in to Claude").click();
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
        sdk_login_view(
            &start.operation_id,
            &start.profile,
            LoginPhase::Waiting,
            true,
        ),
    );
    start
}

pub(super) fn login_ended(
    screen: &mut Harness<'static, Screen>,
    id: &OperationId,
    state: OperationState,
    message: Option<&str>,
) {
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Auth(AuthEvent::AuthOperationCompleted {
            operation: AuthOperationView {
                message: message.map(str::to_owned),
                ..op_view(id, AuthOperationKind::Login, state)
            },
        }));
    screen.run_steps(4);
}

pub(super) fn settings_op(
    id: &OperationId,
    kind: SettingsOperationKind,
    state: OperationState,
    message: Option<&str>,
) -> SettingsOperationView {
    SettingsOperationView {
        kind,
        message: message.map(str::to_owned),
        ..settings_view(id, state)
    }
}

pub(super) fn settings_op_reply(view: SettingsOperationView) -> FeatureReply {
    FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Settings(
        SettingsResult::Operation(view),
    ))))
}

pub(super) fn settings_op_ended(
    screen: &mut Harness<'static, Screen>,
    view: SettingsOperationView,
) {
    screen.state_mut().feature.event(&UiEvent::Settings(
        SettingsEvent::SettingsOperationCompleted { operation: view },
    ));
}

pub(super) fn fetch_of(action: &FeatureAction) -> FetchProviderModels {
    let Command::Settings(SettingsCommand::FetchProviderModels(fetch)) = command_of(action) else {
        panic!("a model fetch was expected");
    };
    fetch.clone()
}

/// The fetch the form sent after its sign-in worked, answered through to the models it found.
pub(super) fn fetched_models(
    screen: &mut Harness<'static, Screen>,
    models: &[&str],
) -> FetchProviderModels {
    let sent = sent_commands(screen);
    assert_eq!(sent.len(), 1, "the models are asked for once");
    let fetch = fetch_of(&sent[0]);
    answer(
        screen,
        sent[0].tag,
        settings_op_reply(settings_op(
            &fetch.operation_id,
            SettingsOperationKind::FetchProviderModels,
            OperationState::Pending,
            None,
        )),
    );
    settings_op_ended(
        screen,
        settings_op(
            &fetch.operation_id,
            SettingsOperationKind::FetchProviderModels,
            OperationState::Ready,
            None,
        ),
    );
    let read = asked(screen);
    let read = read
        .iter()
        .find(|a| {
            matches!(
                &a.request,
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetProviderModels { .. }))
            )
        })
        .expect("the found models are read");
    answer(
        screen,
        read.tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
            ProviderModelCandidates {
                operation_id: fetch.operation_id.clone(),
                provider: fetch.provider.clone(),
                models: models.iter().map(|id| (*id).to_owned()).collect(),
                truncated: false,
                details: Vec::new(),
                account: None,
            },
        )))),
    );
    screen.run_steps(4);
    fetch
}

/// A sign-in that worked: the Add form asks for the models it found, and they arrive.
fn signed_in_with_models(screen: &mut Harness<'static, Screen>, start: &StartLogin) {
    login_ended(screen, &start.operation_id, OperationState::Ready, None);
    fetched_models(screen, &CLAUDE_MODELS);
}

// Given: the Add menu's Claude
// When: its form opens
// Then: it asks to sign in first, offers no template model and no keychain account, has no
//       Save & sign in, cannot fetch models yet, and sends nothing
#[test]
fn a_new_claude_provider_asks_to_sign_in_first_and_offers_no_model_of_its_own() {
    let mut screen = add_claude();
    screen.get_by_label("Not signed in");
    screen.get_by_label("Sign in to Claude");
    screen.get_by_label(
        "Sign in before you save, to list the models this account can use. Nothing is saved until you press Save.",
    );
    screen.get_by_label("Sign in to list the models.");
    assert!(is_disabled(&screen, "Fetch models"));
    capture_themed(&mut screen, "claude-add-a-not-signed-in");
    assert!(screen.query_by_label("Save & sign in").is_none());
    assert!(screen.query_by_label("claude-sonnet").is_none());
    assert!(screen.query_by_label("Credential account").is_none());
    assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 0);
    assert!(sent_commands(&mut screen).is_empty(), "nothing is sent");
}

// Given: the Add form of a Claude provider
// When: Sign in is pressed and the core announces the link
// Then: the login start carries the form as a draft under its name, the link, the code box and
//       Cancel are in the form, Sign in and Save wait, and nothing else is sent
#[test]
fn the_sign_in_of_the_form_is_a_draft_and_waits_for_the_code_in_the_form() {
    let mut screen = add_claude();
    let start = start_draft_sign_in(&mut screen);
    let Some(draft) = start.draft.as_deref() else {
        panic!("the form is sent as a draft");
    };
    assert_eq!(draft.name(), start.profile);
    assert!(draft.is_draft_sign_in_kind());
    screen.get_by_label("Open login page");
    screen.get_by_label("Copy link");
    screen.get_by_label("Sign in in the browser, then paste the code shown on the page.");
    screen.get_by_label("Complete sign-in");
    capture_themed(&mut screen, "claude-add-b-waiting-for-the-code");
    screen.get_by_label("Cancel sign-in");
    assert!(
        screen
            .query_by_label_contains("completes sign-in automatically")
            .is_none(),
        "nothing completes on its own"
    );
    assert!(is_disabled(&screen, "Sign in to Claude"));
    assert!(is_disabled(&screen, "Save"));
    assert!(sent_commands(&mut screen).is_empty());
}

// Given: a sign-in whose code was accepted
// When: the core checks the account
// Then: the form says so and Cancel is off (the core takes none now)
#[test]
fn while_the_account_is_checked_cancel_is_off() {
    let mut screen = add_claude();
    let start = start_draft_sign_in(&mut screen);
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Auth(AuthEvent::LoginChanged {
            login_id: start.operation_id.clone(),
        }));
    screen.run_steps(2);
    let queries = asked(&mut screen);
    answer_login_read(
        &mut screen,
        &queries,
        sdk_login_view(
            &start.operation_id,
            &start.profile,
            LoginPhase::Completing,
            false,
        ),
    );
    screen.get_by_label("Checking the account…");
    capture_themed(&mut screen, "claude-add-c-checking-the-account");
    assert!(is_disabled(&screen, "Cancel sign-in"));
    assert!(is_disabled(&screen, "Save"));
}

// Given: a sign-in that worked
// When: the form is looked at
// Then: it is signed in but not saved, the models the core found are offered (and only those),
//       Sign in again is there, and Save sends the sign-in with the provider and no key
#[test]
fn a_kept_sign_in_lists_its_models_and_the_save_takes_it() {
    let mut screen = add_claude();
    let start = start_draft_sign_in(&mut screen);
    signed_in_with_models(&mut screen, &start);
    screen.get_by_label("Signed in · not saved yet");
    screen.get_by_label("Kept until you save. Discard drops this sign-in.");
    screen.get_by_label("Sign in again");
    screen.get_by_label("claude-opus-5-5");
    screen.get_by_label("claude-sonnet-5-5");
    assert!(
        screen
            .query_by_label("Sign in to list the models.")
            .is_none()
    );

    screen.get_by_label("claude-sonnet-5-5").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("claude-sonnet-5-5").click();
    screen.run_steps(2);
    screen.get_by_label("Add selected (1)").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Add selected (1)").click();
    screen.run_steps(4);
    assert!(
        sent_commands(&mut screen).is_empty(),
        "picking saves nothing"
    );

    screen.get_by_label("Save").click();
    let sent = sent_commands(&mut screen);
    let save = save_provider_of(&sent[0]);
    assert_eq!(save.sign_in, Some(start.operation_id.clone()));
    assert!(save.original_name.is_none());
    assert!(save.api_key.is_none() && save.management_key.is_none());
    let ProviderInput::Subscription { name, models, .. } = &save.provider else {
        panic!("a subscription provider was expected");
    };
    assert_eq!(name, &start.profile);
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["claude-sonnet-5-5"]
    );
}

// Given: a sign-in that worked and listed models
// When: the form is looked at
// Then: the card says it is signed in but not saved and the candidates are offered
#[test]
fn a_sign_in_that_listed_models_is_signed_in_but_not_saved() {
    let mut screen = add_claude();
    let start = start_draft_sign_in(&mut screen);
    signed_in_with_models(&mut screen, &start);
    screen.get_by_label("Signed in · not saved yet");
    screen.get_by_label("claude-opus-5-5");
    capture_themed(&mut screen, "claude-add-d-signed-in-models-listed");
}

// Given: a sign-in that found no models
// When: the form is looked at
// Then: it says so and a model id can be typed
#[test]
fn an_empty_model_list_says_to_type_an_id() {
    let mut screen = add_claude();
    let start = start_draft_sign_in(&mut screen);
    login_ended(
        &mut screen,
        &start.operation_id,
        OperationState::Ready,
        None,
    );
    fetched_models(&mut screen, &[]);
    screen.get_by_label("No models were reported. Type a model id.");
    capture_themed(&mut screen, "claude-add-d2-signed-in-no-models");
    screen.get_by_label("Model ID to add");
}

// Given: sign-ins that end without a kept sign-in (a rejected code, an account that is not a plan)
// When: the core ends them
// Then: the line the core worded is shown under the card, nothing is kept, and Sign in is
//       offered again
#[test]
fn a_failed_sign_in_says_what_the_core_said_and_can_be_made_again() {
    for line in [
        "The code was rejected. Sign in again to get a new one.",
        "This account has no Claude plan. Sign in with a Pro or Max account.",
        "Extra Usage is on for this account. Turn it off in your Claude settings, then sign in again.",
        "Restart evorch to sign in again.",
    ] {
        let mut screen = add_claude();
        let start = start_draft_sign_in(&mut screen);
        login_ended(
            &mut screen,
            &start.operation_id,
            OperationState::Failed {
                code: ErrorCode::InvalidRequest,
            },
            Some(line),
        );
        screen.get_by_label(line);
        screen.get_by_label("Not signed in");
        capture_themed(
            &mut screen,
            &format!(
                "claude-add-failure-{}",
                line.split_whitespace()
                    .take(3)
                    .collect::<Vec<_>>()
                    .join("-")
                    .to_lowercase()
            ),
        );
        assert!(!is_disabled(&screen, "Sign in to Claude"), "{line}");
        assert!(screen.query_by_label("Signed in · not saved yet").is_none());
        assert!(sent_commands(&mut screen).is_empty(), "{line}");
    }
}

// Given: a sign-in that waits for the code, and one that is kept
// When: Discard is pressed
// Then: the core is told to drop the sign-in (the login of that id), the form is gone, and the
//       cancel is not told to the person
#[test]
fn discarding_the_form_drops_its_sign_in_whatever_it_is_doing() {
    for kept in [false, true] {
        let mut screen = add_claude();
        let start = start_draft_sign_in(&mut screen);
        if kept {
            signed_in_with_models(&mut screen, &start);
        }
        screen.get_by_label("Discard").click();
        screen.run_steps(4);
        let sent = sent_commands(&mut screen);
        let dropped: Vec<_> = sent
            .iter()
            .filter_map(|a| match auth_command(a) {
                AuthCommand::CancelLogin(cancel) => Some(cancel.login_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            dropped,
            std::slice::from_ref(&start.operation_id),
            "kept: {kept}"
        );
        if !kept {
            login_ended(
                &mut screen,
                &start.operation_id,
                OperationState::Cancelled {
                    reason: CancelReason::Requested,
                },
                None,
            );
            assert!(screen.query_by_label("Sign-in cancelled.").is_none());
        }
        assert!(screen.query_by_label("Signed in · not saved yet").is_none());
    }
}

// Given: a sign-in that is kept and a form that is saved
// When: the core says it did not keep the sign-in (the save worked), or refuses the save for it
// Then: the person is told in the core's words, and the form never drops the sign-in itself
#[test]
fn a_save_that_could_not_keep_the_sign_in_says_so() {
    for (worked, line) in [
        (true, "Saved. The sign-in could not be kept; sign in again."),
        (
            false,
            "A sign-in for another account is kept under this name. Choose another name.",
        ),
        (false, "The sign-in is no longer kept. Sign in again."),
    ] {
        let mut screen = add_claude();
        let start = start_draft_sign_in(&mut screen);
        signed_in_with_models(&mut screen, &start);
        screen.get_by_label("claude-sonnet-5-5").scroll_to_me();
        screen.run_steps(4);
        screen.get_by_label("claude-sonnet-5-5").click();
        screen.run_steps(2);
        screen.get_by_label("Add selected (1)").scroll_to_me();
        screen.run_steps(4);
        screen.get_by_label("Add selected (1)").click();
        screen.run_steps(4);
        screen.get_by_label("Save").click();
        let sent = sent_commands(&mut screen);
        let save = save_provider_of(&sent[0]);
        answer(
            &mut screen,
            sent[0].tag,
            settings_op_reply(settings_view(&save.operation_id, OperationState::Pending)),
        );
        settings_op_ended(
            &mut screen,
            settings_op(
                &save.operation_id,
                SettingsOperationKind::SaveProvider,
                if worked {
                    OperationState::Ready
                } else {
                    OperationState::Failed {
                        code: ErrorCode::InvalidRequest,
                    }
                },
                Some(line),
            ),
        );
        screen.run_steps(4);
        capture_themed(
            &mut screen,
            &format!(
                "claude-save-{}",
                line.split_whitespace()
                    .take(3)
                    .collect::<Vec<_>>()
                    .join("-")
                    .to_lowercase()
            ),
        );
        screen.get_by_label_contains(line);
        let later = sent_commands(&mut screen);
        assert!(
            later
                .iter()
                .all(|a| !matches!(command_of(a), Command::Auth(AuthCommand::CancelLogin(_)))),
            "{line}: a save never drops the sign-in it names"
        );
        if !worked {
            screen.get_by_label("Signed in · not saved yet");
        }
    }
}

fn sdk_slot(
    state: CredentialState,
    source: SdkSlotSource,
    problem: Option<SdkProblem>,
) -> CredentialSlot {
    CredentialSlot {
        sdk: Some(SdkSlotView { source, problem }),
        kind: ProviderKind::AnthropicSubscription,
        ..slot(
            "claude",
            keyring("claude-acct"),
            state,
            Some(LoginMethod::ClaudeAgentSdk),
        )
    }
}

fn with_sdk_slot(slot: CredentialSlot) -> Harness<'static, Screen> {
    opened(
        SettingsFeature::file_read(),
        providers(),
        FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::Status(AuthStatus {
            revision: Revision(1),
            slots: vec![slot],
        })))),
    )
}

// Given: a saved Claude provider that is signed in on the Agent SDK
// When: its card is drawn
// Then: it says Signed in and offers Sign in again, and nothing of a keychain: no key box, no
//       Sign out, no Remove key, no credential account
#[test]
fn a_saved_managed_provider_shows_no_keychain() {
    let mut screen = with_sdk_slot(sdk_slot(
        CredentialState::Present {
            expires_at_unix: None,
        },
        SdkSlotSource::Managed,
        None,
    ));
    capture_themed(&mut screen, "claude-saved-signed-in");
    screen.get_by_label("Signed in");
    screen.get_by_label("Sign in to Claude");
    for absent in ["Sign out", "Remove key", "Save key", "Credential account"] {
        assert!(screen.query_by_label(absent).is_none(), "{absent}");
    }
    assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 0);

    screen.get_by_label("Sign in to Claude").click();
    let sent = sent_commands(&mut screen);
    let start = start_login_of(&sent[0]);
    assert_eq!(start.profile, "claude");
    assert!(start.draft.is_none(), "a saved provider signs in by name");
}

// Given: a managed provider that is not signed in
// When: its card is drawn
// Then: it says Not signed in with Sign in, and no key box
#[test]
fn a_managed_provider_without_a_sign_in_offers_sign_in_only() {
    let screen = with_sdk_slot(sdk_slot(
        CredentialState::Missing,
        SdkSlotSource::Managed,
        None,
    ));
    screen.get_by_label("Not signed in");
    screen.get_by_label("Sign in to Claude");
    assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 0);
}

// Given: a managed provider that cannot sign in from here, one set up in the config file
// When: its card is drawn
// Then: the reason and the next step are said, and there is no Sign in and no key box; the one
//       set up by hand offers the Config file
#[test]
fn a_provider_that_cannot_sign_in_says_why_and_offers_no_sign_in() {
    for (problem, title, next) in [
        (
            SdkProblem::NoBundledClaudeCode,
            "Claude sign-in is not available in this build",
            "Use the Nix build of evorch.",
        ),
        (
            SdkProblem::UnsupportedPlatform,
            "Claude sign-in is not available on this system",
            "It needs Linux x86_64 or macOS on Apple silicon.",
        ),
        (
            SdkProblem::BindingLost,
            "The sign-in record is missing",
            "To use a different account, add a new provider.",
        ),
        (
            SdkProblem::RecordUnreadable,
            "The sign-in record is unreadable",
            "Add a new provider to sign in.",
        ),
    ] {
        let mut screen = with_sdk_slot(sdk_slot(
            CredentialState::Missing,
            SdkSlotSource::Managed,
            Some(problem),
        ));
        screen.get_by_label(title);
        screen.get_by_label(next);
        capture_themed(
            &mut screen,
            &format!(
                "claude-saved-{}",
                title
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join("-")
                    .to_lowercase()
            ),
        );
        assert!(
            screen.query_by_label("Sign in to Claude").is_none(),
            "{title}"
        );
        assert!(screen.query_by_label("Sign in again").is_none(), "{title}");
        assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 0);
    }
    let mut screen = with_sdk_slot(sdk_slot(
        CredentialState::Missing,
        SdkSlotSource::ConfigFile,
        None,
    ));
    screen.get_by_label("Set up in the config file");
    capture_themed(&mut screen, "claude-saved-set-up-in-the-config-file");
    screen.get_by_label("This provider uses sdk_live from config.toml.");
    screen.get_by_label("Open Config file");
    assert!(screen.query_by_label("Sign in to Claude").is_none());
    assert_eq!(screen.query_all_by_role(Role::PasswordInput).count(), 0);
}
