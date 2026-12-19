//! First-run onboarding: settings with no provider open the Providers screen by themselves, the
//! first provider saved opens the Settings assistant, and nothing opens when providers exist or
//! once the person closed the screen.
use super::*;
use crate::core_client::features::execution::tests::screen_with_capabilities;
use crate::core_client::features::{Capability, FeatureRequest};
use workbench_protocol::conversation::{ConversationQuery, ConversationReply};
use workbench_protocol::namespaces::auth::{
    AuthCommand, AuthOperationKind, AuthOperationView, AuthQuery, AuthReply, AuthResult, AuthStatus,
};
use workbench_protocol::namespaces::settings::SettingsProblem;

const REGISTRATION_SCREEN: &str = "No provider profiles.";
const ASSISTANT: &str = "Settings assistant";
const START: &str = "Start with this model";
const RESTART_NOTICE: &str = "Restart the core to start the Settings assistant";

fn onboarding_screen() -> Harness<'static, Screen> {
    screen_with_capabilities(
        Box::<SettingsFeature>::default(),
        None,
        &[
            Capability::Commands,
            Capability::Queries,
            Capability::SetupAssistant,
        ],
    )
}

fn restartable_onboarding_screen() -> Harness<'static, Screen> {
    screen_with_capabilities(
        Box::<SettingsFeature>::default(),
        None,
        &[
            Capability::Commands,
            Capability::Queries,
            Capability::SetupAssistant,
            Capability::SafeRestart,
        ],
    )
}

fn feature<'a>(screen: &'a mut Harness<'static, Screen>) -> &'a mut SettingsFeature {
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
}

/// The snapshot of a core with `providers` configured, the file read without a problem.
fn core_with(saved: char, providers: &[&str]) -> SettingsSnapshot {
    let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(mut snapshot)))) =
        snapshot(saved, saved)
    else {
        unreachable!()
    };
    snapshot.providers = providers.iter().map(|name| provider(name)).collect();
    *snapshot
}

/// Answers what the screen asks until it asks nothing more: the snapshot of `core`, and whether
/// the core started without providers.
fn serve(
    screen: &mut Harness<'static, Screen>,
    core: &SettingsSnapshot,
    started_without_providers: bool,
) {
    for _ in 0..8 {
        let sent = asked(screen);
        if sent.is_empty() {
            return;
        }
        for action in sent {
            let reply = match &action.request {
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {})) => {
                    FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(
                        Box::new(core.clone()),
                    ))))
                }
                FeatureRequest::Query(Query::Conversation(
                    ConversationQuery::GetSetupAvailability {},
                )) => FeatureReply::Query(Ok(QueryReply::Conversation(
                    ConversationReply::SetupAvailability {
                        started_without_providers,
                    },
                ))),
                FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {})) => {
                    FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::Status(AuthStatus {
                        revision: Revision(1),
                        slots: Vec::new(),
                    }))))
                }
                FeatureRequest::Command(Command::Auth(AuthCommand::RefreshCredentials(
                    refresh,
                ))) => FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Auth(
                    AuthResult::Operation(AuthOperationView {
                        operation: OperationView {
                            operation_id: refresh.operation_id.clone(),
                            state: OperationState::Ready,
                            revision: Revision(1),
                            result: None,
                        },
                        kind: AuthOperationKind::RefreshStatus,
                        profile: None,
                        message: None,
                    }),
                )))),
                _ => continue,
            };
            answer(screen, action.tag, reply);
        }
    }
}

/// The settings changed (a provider was saved): the screen reads them again.
fn settings_changed(screen: &mut Harness<'static, Screen>) {
    feature(screen).stale = true;
}

// Given: settings in their initial state, no provider configured
// When: the window reads the settings for the first time
// Then: the provider registration screen is shown without anything being opened, and the
//       Settings assistant is not offered yet
#[test]
fn fresh_settings_show_the_provider_registration_screen_by_themselves() {
    let mut screen = onboarding_screen();
    serve(&mut screen, &core_with('a', &[]), false);
    screen.get_by_label(REGISTRATION_SCREEN);
    capture_themed(&mut screen, "onboarding-providers");
    assert_eq!(
        feature(&mut screen).modal_tab(),
        Some(SettingsTab::Providers)
    );
    assert!(screen.query_by_label(ASSISTANT).is_none());
}

// Given: the registration screen opened by the onboarding
// When: the first provider is registered and the core lists it
// Then: the Settings assistant opens over the Providers screen, ready to start
#[test]
fn the_first_registered_provider_opens_the_settings_assistant() {
    let mut screen = onboarding_screen();
    serve(&mut screen, &core_with('a', &[]), false);
    screen.get_by_label(REGISTRATION_SCREEN);

    settings_changed(&mut screen);
    serve(&mut screen, &core_with('b', &["local"]), false);
    screen.get_by_label(ASSISTANT);
    capture_themed(&mut screen, "onboarding-assistant");
    assert!(
        screen.query_by_label(START).is_some(),
        "the assistant can be started with the new provider"
    );
    assert!(screen.query_by_label(REGISTRATION_SCREEN).is_none());
}

// Given: a core that started without providers, which the first provider was then added to
// When: the Settings assistant opens after that provider
// Then: it asks for a core restart instead of offering the start (#1750)
#[test]
fn after_the_first_provider_a_core_started_without_providers_asks_for_a_restart() {
    let mut screen = onboarding_screen();
    serve(&mut screen, &core_with('a', &[]), true);
    settings_changed(&mut screen);
    serve(&mut screen, &core_with('b', &["local"]), true);
    screen.get_by_label(ASSISTANT);
    screen.get_by_label(RESTART_NOTICE);
    capture_themed(&mut screen, "onboarding-assistant-restart");
    assert!(screen.query_by_label(START).is_none());
}

// Given: the restart notice of a core that started without providers, on a core that can restart
// When: "Restart now" is pressed
// Then: the screen asks the window to restart the core (the intent the Restart tab serves) and
//       Model Settings closes
#[test]
fn the_restart_notice_leads_to_the_core_restart() {
    let mut screen = restartable_onboarding_screen();
    serve(&mut screen, &core_with('a', &[]), true);
    settings_changed(&mut screen);
    serve(&mut screen, &core_with('b', &["local"]), true);
    screen.get_by_label(RESTART_NOTICE);
    screen.get_by_label("Restart now").click();
    assert!(
        asked(&mut screen)
            .iter()
            .all(|action| !matches!(action.request, FeatureRequest::Command(_))),
        "the restart is the window's, not a command of the settings"
    );

    let state = screen.state_mut();
    assert!(matches!(
        state.frame.settings.as_slice(),
        [SettingsIntent::RestartCore]
    ));
    assert_eq!(feature(&mut screen).modal_tab(), None);
}

// Given: settings that already hold a provider
// When: the window reads the settings
// Then: no screen opens by itself, and nothing opens after later changes either
#[test]
fn existing_providers_open_nothing() {
    let mut screen = onboarding_screen();
    serve(&mut screen, &core_with('a', &["local"]), false);
    assert_eq!(feature(&mut screen).modal_tab(), None);
    assert!(screen.query_by_label(REGISTRATION_SCREEN).is_none());
    assert!(screen.query_by_label(ASSISTANT).is_none());

    settings_changed(&mut screen);
    serve(&mut screen, &core_with('b', &["local", "second"]), false);
    assert_eq!(feature(&mut screen).modal_tab(), None);
    assert!(screen.query_by_label(ASSISTANT).is_none());
}

// Given: a configuration file the core could not read (so the settings are not a fresh state)
// When: the window reads the settings
// Then: no screen opens by itself
#[test]
fn a_file_with_a_problem_is_not_a_fresh_state() {
    let mut screen = onboarding_screen();
    let mut core = core_with('a', &[]);
    core.problem = Some(SettingsProblem::InvalidConfig);
    serve(&mut screen, &core, false);
    assert_eq!(feature(&mut screen).modal_tab(), None);
    assert!(screen.query_by_label(REGISTRATION_SCREEN).is_none());
}

// Given: the registration screen opened by the onboarding
// When: the person closes it without registering anything, and a reconnect reads the settings
//       again with still no provider
// Then: the screen is not opened again by itself in this session
#[test]
fn a_dismissed_providers_screen_is_not_reopened_by_itself() {
    let mut screen = onboarding_screen();
    serve(&mut screen, &core_with('a', &[]), false);
    screen.get_by_label(REGISTRATION_SCREEN);

    screen.get_by_label("Close").click();
    screen.run_steps(3);
    serve(&mut screen, &core_with('a', &[]), false);
    assert_eq!(feature(&mut screen).modal_tab(), None);
    assert!(screen.query_by_label(REGISTRATION_SCREEN).is_none());

    feature(&mut screen).reset();
    serve(&mut screen, &core_with('a', &[]), false);
    assert_eq!(feature(&mut screen).modal_tab(), None);
    assert!(screen.query_by_label(REGISTRATION_SCREEN).is_none());
}

// Given: the registration screen opened by the onboarding and closed without registering
// When: the person opens Model Settings again and registers the first provider
// Then: the Settings assistant is shown
#[test]
fn a_first_provider_registered_after_closing_the_screen_opens_the_assistant() {
    let mut screen = onboarding_screen();
    serve(&mut screen, &core_with('a', &[]), false);
    screen.get_by_label(REGISTRATION_SCREEN);
    screen.get_by_label("Close").click();
    screen.run_steps(3);
    assert!(screen.query_by_label(REGISTRATION_SCREEN).is_none());

    feature(&mut screen).open_modal(SettingsTab::Providers);
    screen.run();
    settings_changed(&mut screen);
    serve(&mut screen, &core_with('b', &["local"]), false);
    screen.get_by_label(ASSISTANT);
    assert!(
        screen.query_by_label(START).is_some(),
        "the assistant can be started with the new provider"
    );
}

// Given: the onboarding finished with the Settings assistant opened
// When: the person closes it, and the core restarts so the settings are read again
// Then: nothing opens again
#[test]
fn a_finished_onboarding_survives_a_reconnect() {
    let mut screen = onboarding_screen();
    serve(&mut screen, &core_with('a', &[]), false);
    settings_changed(&mut screen);
    serve(&mut screen, &core_with('b', &["local"]), false);
    screen.get_by_label(ASSISTANT);

    screen.get_by_label("Close").click();
    screen.run_steps(3);
    feature(&mut screen).reset();
    screen.run_steps(2);
    serve(&mut screen, &core_with('b', &["local"]), false);
    assert_eq!(feature(&mut screen).modal_tab(), None);
    assert!(screen.query_by_label(ASSISTANT).is_none());
}
