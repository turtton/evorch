//! The Max resident sessions field of an Agent SDK profile: what it shows (the saved value, who
//! sets it, and always the value the running core uses), what it refuses before sending, and how
//! one save ends (applied, saved but not applied, refused, lost).
use super::*;
use workbench_protocol::namespaces::settings::{ResidentSessionsView, SaveResidentSessionLimit};

const FIELD: &str = "Max resident sessions";
const SAVE: &str = "Save and apply session limit";
const DISCARD: &str = "Discard session limit";
const REOPEN: &str = "Reopen session limit with the latest settings";
const RELOAD_NOTE: &str =
    "Saving reloads the settings, so any other saved changes are applied to the running core too.";
const REFUSED: &str = "Enter a whole number from 1 to 4294967295.";

fn claude(name: &str) -> ProviderView {
    let mut view = provider(name);
    view.kind = ProviderKind::AnthropicSubscription;
    view.base_url = "https://api.anthropic.com".into();
    view.credential = CredentialRef::Keyring {
        service: "evorch".into(),
        account: name.into(),
    };
    view
}

fn resident(saved: u32, running: Option<u32>, set_by: &[&str]) -> ResidentSessionsView {
    ResidentSessionsView {
        saved,
        running,
        set_by: set_by.iter().map(|name| (*name).to_owned()).collect(),
        profiles: vec!["claude".into()],
    }
}

/// A snapshot with the Agent SDK profile `claude` beside the OpenAI profile `local`.
fn resident_snapshot(
    saved: char,
    applied: Option<char>,
    view: ResidentSessionsView,
) -> FeatureReply {
    let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(mut snapshot)))) =
        snapshot_of(
            saved,
            applied,
            applied.is_none().then_some("a reload failed"),
        )
    else {
        unreachable!()
    };
    snapshot.providers = vec![claude("claude"), provider("local")];
    snapshot.resident_sessions = Some(view);
    FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(snapshot))))
}

/// The Providers tab with `claude` selected, read at revision `a` (applied `a`).
fn loaded_with_resident(view: ResidentSessionsView) -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    answer(
        &mut screen,
        first[0].tag,
        resident_snapshot('a', Some('a'), view),
    );
    screen.set_size(egui::vec2(1100.0, 2200.0));
    open_modal(&mut screen, "Providers");
    select_provider(&mut screen, "claude");
    screen
}

/// The screen reads the settings again: revision `saved`, applied `applied`.
fn read_resident(
    screen: &mut Harness<'static, Screen>,
    saved: char,
    applied: Option<char>,
    view: ResidentSessionsView,
) -> Vec<crate::core_client::features::FeatureAction> {
    // A finished save asks for the snapshot itself; otherwise another client's change is read.
    let mut asked_now = settings_asked(screen);
    if !asked_now.iter().any(is_snapshot_read) {
        screen.state_mut().feature.reset();
        asked_now.extend(settings_asked(screen));
    }
    let at = asked_now
        .iter()
        .position(is_snapshot_read)
        .expect("the screen did not ask for the settings");
    let read = asked_now.remove(at);
    answer(screen, read.tag, resident_snapshot(saved, applied, view));
    screen.run_steps(4);
    asked_now
}

fn is_snapshot_read(action: &crate::core_client::features::FeatureAction) -> bool {
    matches!(
        query_of_or_none(action),
        Some(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
    )
}

fn query_of_or_none(action: &crate::core_client::features::FeatureAction) -> Option<&Query> {
    match &action.request {
        crate::core_client::features::FeatureRequest::Query(query) => Some(query),
        crate::core_client::features::FeatureRequest::Command(_) => None,
    }
}

fn type_resident(screen: &mut Harness<'static, Screen>, text: &str) {
    use egui::{Key, Modifiers};
    screen.get_by_role_and_label(Role::TextInput, FIELD).focus();
    screen.run_steps(2);
    screen.key_press_modifiers(Modifiers::COMMAND, Key::A);
    screen.run_steps(2);
    if text.is_empty() {
        screen.key_press(Key::Backspace);
    } else {
        screen
            .get_by_role_and_label(Role::TextInput, FIELD)
            .type_text(text);
    }
    screen.run_steps(4);
}

fn resident_save(action: &crate::core_client::features::FeatureAction) -> SaveResidentSessionLimit {
    let SettingsCommand::SaveResidentSessionLimit(save) = settings_command(action).clone() else {
        panic!("a session limit save was expected");
    };
    save
}

/// Brings the button into view in the scrolling form and clicks it.
fn click(screen: &mut Harness<'static, Screen>, label: &str) {
    screen.get_by_label(label).scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label(label).click();
    screen.run_steps(4);
}

fn shows(screen: &Harness<'static, Screen>, text: &str) -> bool {
    screen.query_all_by_label_contains(text).next().is_some()
}

fn save_enabled(screen: &Harness<'static, Screen>) -> bool {
    !screen.get_by_label(SAVE).accesskit_node().is_disabled()
}

/// Saves what is typed and returns the command that was sent.
fn send_save(screen: &mut Harness<'static, Screen>) -> SaveResidentSessionLimit {
    click(screen, SAVE);
    let sent: Vec<_> = asked(screen)
        .into_iter()
        .filter(|action| {
            matches!(
                settings_command_of(action),
                Some(SettingsCommand::SaveResidentSessionLimit(_))
            )
        })
        .collect();
    assert_eq!(sent.len(), 1);
    resident_save(&sent[0])
}

fn finish(
    screen: &mut Harness<'static, Screen>,
    id: &OperationId,
    state: OperationState,
    written: Option<char>,
    message: Option<&str>,
) {
    let mut ended = view(id, SettingsOperationKind::SaveResidentSessionLimit, state);
    ended.revision = written.map(revision);
    ended.message = message.map(str::to_owned);
    screen.state_mut().feature.event(&completed(ended));
    screen.run_steps(4);
}

// Given: an Agent SDK profile and an OpenAI one, with the limit unset, set by one profile, and
//        set by two
// When: each is selected
// Then: only the Agent SDK profile shows the field, with the saved value, where it comes from
//       and the value the running core uses
#[test]
fn the_field_is_shown_for_an_agent_sdk_profile_with_its_source_and_running_value() {
    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    screen.get_by_role_and_label(Role::TextInput, FIELD);
    assert!(screen.query_all_by_value("10").next().is_some());
    assert!(shows(&screen, "Default (no profile sets it)."));
    assert!(shows(&screen, "Running core uses: 10"));
    assert!(!shows(&screen, "is not applied to the running core yet"));
    select_provider(&mut screen, "local");
    assert!(screen.query_by_label(FIELD).is_none());

    let screen = loaded_with_resident(resident(3, Some(3), &["claude"]));
    assert!(shows(&screen, "Set by providers.claude."));
    let screen = loaded_with_resident(resident(3, Some(3), &["a", "b"]));
    assert!(shows(
        &screen,
        "Set by providers.a, providers.b; saving changes each."
    ));
}

// Given: a saved and running limit of 10
// When: an empty text, 0, -1, 1.5, abc and 4294967296 are typed and saved, then 4, and `010`
// Then: each refused text shows the reason and sends nothing, and the running value 10 stays
//       visible throughout; 4 sends the limit with the opened revision; `010` is not an edit
#[test]
fn a_text_that_is_not_a_positive_whole_number_is_refused_before_sending() {
    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    for text in ["", "0", "-1", "1.5", "abc", "4294967296"] {
        type_resident(&mut screen, text);
        assert!(save_enabled(&screen), "{text:?} is an edit");
        assert!(shows(&screen, "Running core uses: 10"), "{text:?}");
        click(&mut screen, SAVE);
        screen.run_steps(4);
        assert!(asked(&mut screen).is_empty(), "{text:?} is sent");
        assert!(shows(&screen, REFUSED), "{text:?}: no reason shown");
        assert!(shows(&screen, "Running core uses: 10"), "{text:?}");
    }

    type_resident(&mut screen, "010");
    assert!(!save_enabled(&screen), "010 is the saved 10");
    assert!(screen.get_by_label(DISCARD).accesskit_node().is_disabled());

    type_resident(&mut screen, "4");
    assert!(shows(&screen, "Running core uses: 10"));
    let save = send_save(&mut screen);
    assert_eq!(save.expected_revision, revision('a'));
    assert_eq!(save.max_resident_sessions, 4);
}

// Given: a limit of 10 saved, applied and running
// When: 4 is saved, the core applies it, and the screen reads the new snapshot; then 5 is saved,
//       the core saved it but could not apply it; then a reload applies it
// Then: while a save runs and until the new snapshot, the screen says 10 is in use; after the
//       success it says 4 with no warning; after the failure it says the limit was saved but not
//       applied, still shows 4 in use with the not-applied warning and keeps 5 in the field; a
//       later snapshot with 5 running clears the warning
#[test]
fn the_running_value_follows_the_core_and_a_failed_apply_is_not_hidden() {
    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    type_resident(&mut screen, "4");
    let save = send_save(&mut screen);
    screen.run_steps(4);
    assert!(shows(&screen, "Running core uses: 10"), "while it runs");
    assert!(
        screen
            .get_by_role_and_label(Role::TextInput, FIELD)
            .accesskit_node()
            .is_disabled()
    );

    finish(
        &mut screen,
        &save.operation_id,
        OperationState::Ready,
        Some('b'),
        None,
    );
    assert!(shows(
        &screen,
        "Session limit saved and applied to the running core."
    ));
    read_resident(
        &mut screen,
        'b',
        Some('b'),
        resident(4, Some(4), &["claude"]),
    );
    assert!(shows(&screen, "Running core uses: 4"));
    assert!(!shows(&screen, "is not applied to the running core yet"));
    assert!(screen.query_all_by_value("4").next().is_some());
    assert!(!save_enabled(&screen));

    type_resident(&mut screen, "5");
    let save = send_save(&mut screen);
    finish(
        &mut screen,
        &save.operation_id,
        OperationState::Failed {
            code: ErrorCode::Internal,
        },
        Some('c'),
        Some("a project did not load"),
    );
    assert!(shows(
        &screen,
        "The session limit was saved, but applying it failed: a project did not load Press Try again to retry."
    ));
    read_resident(&mut screen, 'c', None, resident(5, Some(4), &["claude"]));
    assert!(shows(&screen, "Running core uses: 4"));
    assert!(shows(
        &screen,
        "The saved value (5) is not applied to the running core yet."
    ));
    assert!(screen.query_all_by_value("5").next().is_some());

    read_resident(
        &mut screen,
        'c',
        Some('c'),
        resident(5, Some(5), &["claude"]),
    );
    assert!(shows(&screen, "Running core uses: 5"));
    assert!(!shows(&screen, "is not applied to the running core yet"));
}

// Given: a save that the core refuses as stale, and one that is lost
// When: a newer snapshot is read, the field is reopened, and the lost operation is dropped
// Then: the typed text stays until reopened, the reopen offers the newest settings and sends the
//       newest revision, and a lost operation frees the field
#[test]
fn a_stale_refusal_offers_a_reopen_and_a_lost_operation_frees_the_field() {
    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    type_resident(&mut screen, "6");
    let save = send_save(&mut screen);
    finish(
        &mut screen,
        &save.operation_id,
        OperationState::Failed {
            code: ErrorCode::StaleRevision,
        },
        None,
        Some("the settings changed since this revision"),
    );
    let rest = read_resident(
        &mut screen,
        'b',
        Some('b'),
        resident(8, Some(8), &["claude"]),
    );
    // The stale refusal also has the core read the file again; the field waits for that.
    let refresh = rest
        .iter()
        .find_map(|action| match settings_command_of(action) {
            Some(SettingsCommand::RefreshSettings(refresh)) => Some(refresh.operation_id.clone()),
            _ => None,
        })
        .expect("the stale refusal asks the core to read the file again");
    screen.state_mut().feature.event(&completed(view(
        &refresh,
        SettingsOperationKind::Refresh,
        OperationState::Ready,
    )));
    screen.run_steps(4);
    assert!(shows(&screen, "saving will be refused"));
    assert!(screen.query_all_by_value("6").next().is_some());
    click(&mut screen, REOPEN);
    screen.run_steps(4);
    assert!(screen.query_by_label(REOPEN).is_none());
    assert!(screen.query_all_by_value("8").next().is_some());
    type_resident(&mut screen, "9");
    assert_eq!(send_save(&mut screen).expected_revision, revision('b'));

    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    type_resident(&mut screen, "7");
    let save = send_save(&mut screen);
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
        .operation_lost(&save.operation_id, None);
    screen.run_steps(4);
    assert!(
        !screen
            .get_by_role_and_label(Role::TextInput, FIELD)
            .accesskit_node()
            .is_disabled(),
        "a lost operation no longer keeps the field busy"
    );
    assert!(screen.query_all_by_value("7").next().is_some());
}

// Given: a save the core refused when the command was accepted (it never ran)
// When: the refusal arrives
// Then: the field is free again with the typed 4, the running value 10 is still shown, and a new
//       save is a new operation
#[test]
fn a_refused_command_keeps_the_typed_value_and_the_running_value() {
    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    type_resident(&mut screen, "4");
    click(&mut screen, SAVE);
    let sent = asked(&mut screen);
    let first = resident_save(&sent[0]);
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::new("refused by the core"))),
    );
    screen.run_steps(4);

    assert!(screen.query_all_by_value("4").next().is_some());
    assert!(shows(&screen, "Running core uses: 10"));
    assert!(save_enabled(&screen));
    let second = send_save(&mut screen);
    assert_ne!(first.operation_id, second.operation_id);
}

// Given: an edited provider form, an unsaved limit, and a saved change waiting for a reload
// When: the Agent SDK profile is shown
// Then: the field is off with the reason while the form is edited; an unsaved limit blocks
//       choosing another provider; the waiting-change warning shows only when a reload is waiting
#[test]
fn the_field_waits_for_the_provider_form_and_warns_about_other_saved_changes() {
    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    assert!(!shows(
        &screen,
        "Other saved changes are waiting for a reload"
    ));
    assert!(
        shows(&screen, RELOAD_NOTE),
        "the save action always says the reload applies other saved changes"
    );

    type_resident(&mut screen, "4");
    assert!(
        screen
            .get_by_role_and_label(Role::Button, "local")
            .accesskit_node()
            .is_disabled(),
        "an unsaved limit blocks choosing another provider"
    );
    let feature = screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature");
    feature.request_close();
    assert!(
        feature.confirm_close,
        "closing asks before dropping the text"
    );
    assert!(feature.modal.is_some());
    feature.confirm_close = false;
    click(&mut screen, DISCARD);
    screen.run_steps(4);
    assert!(screen.query_all_by_value("10").next().is_some());
    assert!(
        !screen
            .get_by_role_and_label(Role::Button, "local")
            .accesskit_node()
            .is_disabled()
    );

    edit_provider(&mut screen);
    assert!(
        screen
            .get_by_role_and_label(Role::TextInput, FIELD)
            .accesskit_node()
            .is_disabled()
    );
    assert!(shows(
        &screen,
        "Save or discard the provider changes first."
    ));

    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    read_resident(&mut screen, 'b', Some('a'), resident(10, Some(10), &[]));
    assert!(shows(
        &screen,
        "Other saved changes are waiting for a reload. Saving this limit reloads the settings and applies them too."
    ));
}

// Given: only the session limit is edited, the provider form is not
// When: the provider form's footer is shown
// Then: its Discard stays off (it has nothing of the form to drop) while "Discard session limit"
//       is on; once the form is edited too, the footer Discard is on and drops the form but
//       leaves the typed limit
#[test]
fn the_form_discard_does_not_count_the_typed_limit() {
    let mut screen = loaded_with_resident(resident(10, Some(10), &[]));
    type_resident(&mut screen, "4");
    assert!(
        screen
            .get_by_label("Discard")
            .accesskit_node()
            .is_disabled(),
        "a typed limit alone must not enable the form's Discard"
    );
    assert!(!screen.get_by_label(DISCARD).accesskit_node().is_disabled());

    edit_provider(&mut screen);
    assert!(
        !screen
            .get_by_label("Discard")
            .accesskit_node()
            .is_disabled(),
        "an edited form enables its Discard"
    );
    screen.get_by_label("Discard").click();
    screen.run_steps(4);
    assert!(
        screen
            .get_by_label("Discard")
            .accesskit_node()
            .is_disabled()
    );
    assert!(screen.query_all_by_value("4").next().is_some());
    assert!(!screen.get_by_label(DISCARD).accesskit_node().is_disabled());
}

fn settings_command_of(
    action: &crate::core_client::features::FeatureAction,
) -> Option<&SettingsCommand> {
    match &action.request {
        crate::core_client::features::FeatureRequest::Command(Command::Settings(command)) => {
            Some(command)
        }
        _ => None,
    }
}
