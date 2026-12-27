//! The Cloud (Fly.io) card of Features drawn headless: what it sends and when, what it shows of
//! the core's answer, and that a typed token stays nowhere.
use super::*;
use crate::core_client::features::{FeatureAction, FeatureRequest};
use workbench_protocol::{
    errors::ErrorCode,
    namespaces::auth::{
        AuthCommand, AuthEvent, AuthOperationKind, AuthOperationView, AuthQuery, AuthReply,
        AuthResult, CloudCredential, CloudProvider, CloudTokenState,
    },
};

const FIELD: &str = "Fly.io API token";
const SENTINEL: &str = "SENTINEL-fly-7d2a91c4";

const UNCHECKED: &str = "The token has not been checked yet.";
const UNSET: &str = "No Fly.io token is stored.";
const UNAVAILABLE: &str = "There is no usable credential store (start or unlock a Secret Service).";

fn stored_mark() -> String {
    icons::with_icon(icons::CHECK_CIRCLE, "stored")
}

fn button(label: &str) -> String {
    let icon = match label {
        "Store" => icons::KEY,
        "Replace" => icons::SWAP,
        "Remove" => icons::TRASH,
        _ => return label.to_owned(),
    };
    icons::with_icon(icon, label)
}

fn settings<'a>(screen: &'a mut Harness<'static, Screen>) -> &'a mut SettingsFeature {
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
}

/// The cloud requests among `actions`, the rest being the modal's other reads.
fn cloud(actions: Vec<FeatureAction>) -> Vec<FeatureAction> {
    actions
        .into_iter()
        .filter(|action| {
            matches!(
                action.request,
                FeatureRequest::Query(Query::Auth(_)) | FeatureRequest::Command(Command::Auth(_))
            )
        })
        .collect()
}

fn is_state_query(action: &FeatureAction) -> bool {
    matches!(
        &action.request,
        FeatureRequest::Query(Query::Auth(AuthQuery::GetCloudCredential { .. }))
    )
}

fn looked_up(action: &FeatureAction) -> Option<&OperationId> {
    match &action.request {
        FeatureRequest::Query(Query::Auth(AuthQuery::GetAuthOperation { operation_id })) => {
            Some(operation_id)
        }
        _ => None,
    }
}

/// The operation and kind of a cloud command.
fn sent(action: &FeatureAction) -> (OperationId, AuthOperationKind) {
    match command_of(action) {
        Command::Auth(AuthCommand::StoreCloudToken(c)) => {
            (c.operation_id.clone(), AuthOperationKind::StoreCloudToken)
        }
        Command::Auth(AuthCommand::RemoveCloudToken(c)) => {
            (c.operation_id.clone(), AuthOperationKind::RemoveCloudToken)
        }
        Command::Auth(AuthCommand::RefreshCloudCredential(c)) => (
            c.operation_id.clone(),
            AuthOperationKind::RefreshCloudCredential,
        ),
        other => panic!("not a cloud command: {other:?}"),
    }
}

/// Opens the Features modal and returns the cloud requests it made.
fn open(screen: &mut Harness<'static, Screen>) -> Vec<FeatureAction> {
    settings(screen).open_features();
    let actions = asked(screen);
    let view = actions
        .iter()
        .find(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetFeatureSettings {}))
            )
        })
        .expect("the feature view is read when the modal opens")
        .tag;
    answer(screen, view, feature_view('a', true));
    let mut actions = cloud(actions);
    actions.extend(cloud(asked(screen)));
    screen.run_steps(8);
    actions
}

fn credential(state: CloudTokenState) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::CloudCredential(
        CloudCredential {
            provider: CloudProvider::Fly,
            state,
        },
    ))))
}

fn operation(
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
        profile: None,
        message: None,
    }
}

fn accepted(view: AuthOperationView) -> FeatureReply {
    FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Auth(
        AuthResult::Operation(view),
    ))))
}

fn done(view: AuthOperationView) -> UiEvent {
    UiEvent::Auth(AuthEvent::AuthOperationCompleted { operation: view })
}

fn looked(view: AuthOperationView) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::Operation(view))))
}

fn refusal(code: Option<ErrorCode>, message: &str) -> FeatureError {
    let mut error = FeatureError::new(message);
    error.code = code;
    error
}

fn lost_reply() -> FeatureReply {
    FeatureReply::Command(Err(FeatureError::outcome_unknown("OutcomeUnknown: r1")))
}

fn not_known() -> FeatureReply {
    FeatureReply::Query(Err(refusal(Some(ErrorCode::NotFound), "unknown operation")))
}

/// The modal open, with `state` as the core's answer.
fn opened(state: CloudTokenState) -> Harness<'static, Screen> {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1000.0, 1000.0));
    let first = open(&mut screen);
    let query = first
        .iter()
        .find(|action| is_state_query(action))
        .expect("the state is read when the modal opens");
    answer(&mut screen, query.tag, credential(state));
    screen.run_steps(8);
    screen
}

/// Ends the refresh the card sent by itself for an unchecked state.
fn finish(screen: &mut Harness<'static, Screen>, action: &FeatureAction) {
    let (id, kind) = sent(action);
    answer(
        screen,
        action.tag,
        accepted(operation(&id, kind, OperationState::Ready)),
    );
}

fn says(screen: &Harness<'static, Screen>, text: &str) -> bool {
    screen.query_all_by_label_contains(text).next().is_some()
}

fn has_button(screen: &Harness<'static, Screen>, label: &str) -> bool {
    screen
        .query_by_role_and_label(Role::Button, &button(label))
        .is_some()
}

fn click(screen: &mut Harness<'static, Screen>, label: &str) {
    let label = button(label);
    screen
        .get_by_role_and_label(Role::Button, &label)
        .scroll_to_me();
    screen.run_steps(8);
    screen.get_by_role_and_label(Role::Button, &label).click();
    screen.run_steps(8);
}

fn disabled(screen: &Harness<'static, Screen>, label: &str) -> bool {
    screen
        .get_by_role_and_label(Role::Button, &button(label))
        .accesskit_node()
        .is_disabled()
}

fn field_value(screen: &Harness<'static, Screen>) -> String {
    screen
        .get_by_role_and_label(Role::TextInput, FIELD)
        .accesskit_node()
        .value()
        .unwrap_or_default()
        .to_owned()
}

fn screen_text(screen: &Harness<'static, Screen>) -> String {
    let mut all = String::new();
    for node in screen.root().children_recursive() {
        let node = node.accesskit_node();
        all.push_str(node.label().as_deref().unwrap_or_default());
        all.push('\n');
        all.push_str(node.value().as_deref().unwrap_or_default());
        all.push('\n');
    }
    all
}

fn focus_field(screen: &mut Harness<'static, Screen>) {
    screen
        .get_by_role_and_label(Role::TextInput, FIELD)
        .scroll_to_me();
    screen.run_steps(8);
    screen.get_by_role_and_label(Role::TextInput, FIELD).click();
    screen.run_steps(5);
}

/// Types two edits, each left long enough to become an undo point of the field.
fn type_with_history(screen: &mut Harness<'static, Screen>) {
    focus_field(screen);
    for text in [SENTINEL, "-more"] {
        screen
            .get_by_role_and_label(Role::TextInput, FIELD)
            .type_text(text);
        screen.run_steps(5);
        // The text field keeps an undo point only once its text has been still for a while.
        screen.run_steps(200);
    }
    assert!(!field_value(screen).is_empty());
}

fn undo_and_redo_leave_the_field_empty(screen: &mut Harness<'static, Screen>, how: &str) {
    assert_eq!(field_value(screen), "", "{how}: before undo");
    focus_field(screen);
    for (step, modifiers, key) in [
        ("undo", egui::Modifiers::COMMAND, egui::Key::Z),
        (
            "redo",
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            egui::Key::Z,
        ),
        ("redo (ctrl-y)", egui::Modifiers::COMMAND, egui::Key::Y),
    ] {
        screen.key_press_modifiers(modifiers, key);
        screen.run_steps(3);
        assert_eq!(field_value(screen), "", "{how}: after {step}");
        assert!(
            !screen_text(screen).contains(SENTINEL),
            "{how}: after {step}"
        );
        assert!(settings(screen).auth.cloud.token.is_empty(), "{how}");
    }
}

/// Types the sentinel and presses Store; returns the command.
fn store(screen: &mut Harness<'static, Screen>) -> FeatureAction {
    focus_field(screen);
    screen
        .get_by_role_and_label(Role::TextInput, FIELD)
        .type_text(SENTINEL);
    screen.run_steps(5);
    click(screen, "Store");
    let mut actions = cloud(asked(screen));
    assert_eq!(actions.len(), 1, "one command");
    actions.remove(0)
}

// Given: a core that has not looked at the token
// When: the modal is opened, closed and opened again, resynced, and reconnected
// Then: the core is asked to look once per connection, and a resync shows nothing of before
#[test]
fn the_core_is_asked_to_look_once_per_connection() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1000.0, 1000.0));
    let first = open(&mut screen);
    assert_eq!(first.len(), 1);
    assert!(is_state_query(&first[0]));
    answer(
        &mut screen,
        first[0].tag,
        credential(CloudTokenState::Unchecked),
    );
    let refresh = cloud(asked(&mut screen));
    assert_eq!(refresh.len(), 1);
    assert_eq!(
        sent(&refresh[0]).1,
        AuthOperationKind::RefreshCloudCredential
    );
    finish(&mut screen, &refresh[0]);
    let read = cloud(asked(&mut screen));
    assert!(read.iter().all(is_state_query));
    answer(
        &mut screen,
        read[0].tag,
        credential(CloudTokenState::Unchecked),
    );
    assert!(cloud(asked(&mut screen)).is_empty());

    screen.get_by_role_and_label(Role::Button, "Close").click();
    screen.run_steps(8);
    let again = open(&mut screen);
    assert_eq!(again.len(), 1);
    assert!(is_state_query(&again[0]));
    answer(
        &mut screen,
        again[0].tag,
        credential(CloudTokenState::Unchecked),
    );
    assert!(cloud(asked(&mut screen)).is_empty());

    // A resync on the same connection: what was known is not shown while it is read again.
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Auth(AuthEvent::CloudCredentialChanged {
            provider: CloudProvider::Fly,
        }));
    let changed = cloud(asked(&mut screen));
    answer(
        &mut screen,
        changed[0].tag,
        credential(CloudTokenState::Set),
    );
    assert!(says(&screen, &stored_mark()));
    screen.state_mut().feature.reset();
    let resync = cloud(asked(&mut screen));
    screen.run_steps(8);
    assert!(!says(&screen, &stored_mark()));
    assert!(says(&screen, UNCHECKED));
    assert!(!has_button(&screen, "Replace") && !has_button(&screen, "Remove"));
    assert_eq!(resync.len(), 1);
    assert!(is_state_query(&resync[0]));
    answer(
        &mut screen,
        resync[0].tag,
        credential(CloudTokenState::Unchecked),
    );
    assert!(cloud(asked(&mut screen)).is_empty());

    for (state, looks) in [(CloudTokenState::Set, 0), (CloudTokenState::Unchecked, 1)] {
        screen.state_mut().feature.disconnected();
        screen.state_mut().feature.reset();
        let read = cloud(asked(&mut screen));
        assert_eq!(read.len(), 1, "{state:?}");
        assert!(is_state_query(&read[0]));
        answer(&mut screen, read[0].tag, credential(state));
        assert_eq!(cloud(asked(&mut screen)).len(), looks, "{state:?}");
    }
}

// Given: each state of the token
// When: the card is drawn
// Then: it shows that state's line alone
#[test]
fn each_state_is_shown_with_its_own_line() {
    let lines = [
        UNCHECKED.to_owned(),
        UNSET.to_owned(),
        stored_mark(),
        UNAVAILABLE.to_owned(),
    ];
    for (state, line) in [
        CloudTokenState::Unchecked,
        CloudTokenState::Unset,
        CloudTokenState::Set,
        CloudTokenState::Unavailable,
    ]
    .into_iter()
    .zip(&lines)
    {
        let screen = opened(state);
        for other in &lines {
            assert_eq!(says(&screen, other), other == line, "{state:?}: {other}");
        }
        assert_eq!(field_value(&screen), "");
        assert_eq!(has_button(&screen, "Remove"), state == CloudTokenState::Set);
    }
}

// Given: a typed token
// When: Store is pressed, the operation ends and undo is asked for
// Then: it is sent once, is gone from the field at once and cannot be brought back
#[test]
fn a_stored_token_leaves_the_field_in_one_command() {
    let mut screen = opened(CloudTokenState::Unset);
    type_with_history(&mut screen);
    click(&mut screen, "Store");
    let actions = cloud(asked(&mut screen));
    assert_eq!(actions.len(), 1);
    let Command::Auth(AuthCommand::StoreCloudToken(command)) = command_of(&actions[0]) else {
        panic!("a store command");
    };
    assert_eq!(command.value.expose(), format!("{SENTINEL}-more"));
    assert!(!format!("{:?}", command_of(&actions[0])).contains(SENTINEL));
    assert_eq!(field_value(&screen), "");
    assert!(!screen_text(&screen).contains(SENTINEL));
    finish(&mut screen, &actions[0]);
    assert!(says(&screen, "The token is stored. It is not shown again."));
    let read = cloud(asked(&mut screen));
    assert!(read.iter().all(is_state_query));
    answer(&mut screen, read[0].tag, credential(CloudTokenState::Set));
    screen.run_steps(8);
    undo_and_redo_leave_the_field_empty(&mut screen, "after storing");
    assert!(cloud(asked(&mut screen)).is_empty());
}

// Given: a store whose reply is pending when the connection goes
// When: the new snapshot arrives
// Then: the operation is asked for, not sent again, and its end is read
#[test]
fn a_reconnect_looks_the_operation_up_and_does_not_send_again() {
    let mut screen = opened(CloudTokenState::Unset);
    let command = store(&mut screen);
    let (id, kind) = sent(&command);
    answer(
        &mut screen,
        command.tag,
        accepted(operation(&id, kind, OperationState::Pending)),
    );
    screen.state_mut().feature.disconnected();
    screen.state_mut().feature.reset();
    let actions = cloud(asked(&mut screen));
    assert_eq!(actions.len(), 2);
    let read = actions.iter().find(|a| is_state_query(a)).unwrap();
    let lookup = actions.iter().find(|a| looked_up(a) == Some(&id)).unwrap();
    answer(&mut screen, read.tag, credential(CloudTokenState::Unset));
    answer(
        &mut screen,
        lookup.tag,
        looked(operation(&id, kind, OperationState::Ready)),
    );
    let again = cloud(asked(&mut screen));
    assert_eq!(again.len(), 1);
    assert!(is_state_query(&again[0]));
    assert!(says(&screen, "The token is stored. It is not shown again."));
}

// Given: a store whose completion arrives before its reply
// When: the pending reply arrives
// Then: the card stays done
#[test]
fn a_late_pending_reply_does_not_make_the_card_busy_again() {
    let mut screen = opened(CloudTokenState::Unset);
    let command = store(&mut screen);
    let (id, kind) = sent(&command);
    screen
        .state_mut()
        .feature
        .event(&done(operation(&id, kind, OperationState::Ready)));
    answer(
        &mut screen,
        command.tag,
        accepted(operation(&id, kind, OperationState::Pending)),
    );
    screen.run_steps(8);
    assert!(!disabled(&screen, "Check again"));
    assert!(cloud(asked(&mut screen)).iter().all(is_state_query));
}

// Given: a store whose reply was lost, or whose operation the core no longer knows
// When: the lookup answers
// Then: the operation is looked up without sending again, and an unknown end says so
#[test]
fn a_lost_reply_is_looked_up_and_an_unknown_end_is_said() {
    let mut screen = opened(CloudTokenState::Unset);
    let command = store(&mut screen);
    let (id, _) = sent(&command);
    answer(&mut screen, command.tag, lost_reply());
    let actions = cloud(asked(&mut screen));
    assert_eq!(actions.len(), 1);
    assert_eq!(looked_up(&actions[0]), Some(&id));
    answer(&mut screen, actions[0].tag, not_known());
    assert!(says(&screen, "the result is not known"));
    assert!(!disabled(&screen, "Check again"));
    let read = cloud(asked(&mut screen));
    assert_eq!(read.len(), 1);
    assert!(is_state_query(&read[0]));
}

// Given: a state query in flight when the snapshot is replaced
// When: its reply arrives afterwards
// Then: it is dropped, and the new query's answer is shown
#[test]
fn a_reply_from_before_the_snapshot_is_dropped() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1000.0, 1000.0));
    let first = open(&mut screen);
    screen.state_mut().feature.reset();
    let second = cloud(asked(&mut screen));
    assert_eq!(second.len(), 1);
    assert_ne!(first[0].tag, second[0].tag);
    answer(&mut screen, first[0].tag, credential(CloudTokenState::Set));
    assert!(!says(&screen, &stored_mark()));
    answer(
        &mut screen,
        second[0].tag,
        credential(CloudTokenState::Unset),
    );
    screen.run_steps(8);
    assert!(says(&screen, UNSET));
}

// Given: a store whose reply was lost, then a new snapshot
// When: the refusing receipt arrives under the command's tag, before or after the lookup says the
//       operation is unknown
// Then: the refusal is shown, the card is not busy, nothing is sent again and the tag is done
#[test]
fn a_refusing_receipt_after_a_lost_reply_is_shown() {
    for unknown_first in [false, true] {
        let mut screen = opened(CloudTokenState::Unset);
        let command = store(&mut screen);
        let (id, _) = sent(&command);
        answer(&mut screen, command.tag, lost_reply());
        let _ = asked(&mut screen);
        screen.state_mut().feature.reset();
        let actions = cloud(asked(&mut screen));
        let read = actions.iter().find(|a| is_state_query(a)).unwrap().tag;
        let lookup = actions
            .iter()
            .find(|a| looked_up(a) == Some(&id))
            .unwrap()
            .tag;
        answer(&mut screen, read, credential(CloudTokenState::Unset));
        if unknown_first {
            answer(&mut screen, lookup, not_known());
            assert!(says(&screen, "the result is not known"));
        }
        answer(
            &mut screen,
            command.tag,
            FeatureReply::Command(Err(refusal(None, "refused by the core"))),
        );
        screen.run_steps(8);
        let note = "The token was not stored: refused by the core.";
        assert!(says(&screen, note), "unknown first: {unknown_first}");
        assert!(!says(&screen, "the result is not known"));
        if !unknown_first {
            answer(&mut screen, lookup, not_known());
            assert!(says(&screen, note));
            assert!(!says(&screen, "the result is not known"));
        }
        assert!(!disabled(&screen, "Check again"));
        // The tag is waited for no more.
        answer(
            &mut screen,
            command.tag,
            FeatureReply::Command(Err(refusal(None, "a second receipt"))),
        );
        screen.run_steps(8);
        assert!(!says(&screen, "a second receipt"));
        assert!(
            cloud(asked(&mut screen))
                .iter()
                .all(|action| matches!(action.request, FeatureRequest::Query(_)))
        );
    }
}

// Given: a stored token
// When: Remove is pressed, kept, pressed again and confirmed
// Then: only the confirmation sends one remove
#[test]
fn a_remove_is_asked_first_and_sent_once() {
    let mut screen = opened(CloudTokenState::Set);
    let question = "Remove the stored Fly.io token? Nothing else is changed.";
    // With the app's theme and fonts, as the product draws it, the row of a stored token fits
    // the modal.
    crate::theme::install(&screen.ctx);
    screen.run_steps(8);
    let label = button("Remove");
    let remove = screen.get_by_role_and_label(Role::Button, &label).rect();
    let close = screen.get_by_role_and_label(Role::Button, "Close").rect();
    assert!(remove.right() <= close.right(), "{remove:?} {close:?}");
    click(&mut screen, "Remove");
    assert!(says(&screen, question));
    click(&mut screen, "Keep");
    assert!(!says(&screen, question));
    assert!(cloud(asked(&mut screen)).is_empty());
    click(&mut screen, "Remove");
    click(&mut screen, "Remove token");
    let actions = cloud(asked(&mut screen));
    assert_eq!(actions.len(), 1);
    assert_eq!(sent(&actions[0]).1, AuthOperationKind::RemoveCloudToken);
    finish(&mut screen, &actions[0]);
    assert!(says(&screen, "The token was removed."));
}

// Given: a token typed into the field, which the field keeps an undo history of
// When: the modal is closed and reopened, the connection goes and comes back while the modal is
//       open or closed, and undo and redo are asked for
// Then: the field stays empty
#[test]
fn undo_cannot_bring_a_typed_token_back() {
    for how in [
        "reopened",
        "reconnected while open",
        "reconnected while closed",
    ] {
        let mut screen = opened(CloudTokenState::Unset);
        type_with_history(&mut screen);
        let close = |screen: &mut Harness<'static, Screen>| {
            screen.get_by_role_and_label(Role::Button, "Close").click();
            screen.run_steps(8);
        };
        let reconnect = |screen: &mut Harness<'static, Screen>| {
            screen.state_mut().feature.disconnected();
            screen.state_mut().feature.reset();
        };
        let reads = match how {
            "reopened" => {
                close(&mut screen);
                open(&mut screen)
            }
            "reconnected while open" => {
                reconnect(&mut screen);
                cloud(asked(&mut screen))
            }
            _ => {
                close(&mut screen);
                reconnect(&mut screen);
                screen.run_steps(8);
                open(&mut screen)
            }
        };
        for read in reads.iter().filter(|action| is_state_query(action)) {
            answer(&mut screen, read.tag, credential(CloudTokenState::Unset));
        }
        screen.run_steps(8);
        undo_and_redo_leave_the_field_empty(&mut screen, how);
    }
}

// Given: the modal open
// When: the core says the cloud credential changed
// Then: the state is read again and nothing else is sent
#[test]
fn a_change_event_only_reads_the_state_again() {
    let mut screen = opened(CloudTokenState::Unset);
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Auth(AuthEvent::CloudCredentialChanged {
            provider: CloudProvider::Fly,
        }));
    let actions = cloud(asked(&mut screen));
    assert_eq!(actions.len(), 1);
    assert!(is_state_query(&actions[0]));
}

// Given: a message of the provider credentials
// When: a cloud operation runs and fails
// Then: the provider credentials are neither busy nor say anything else
#[test]
fn a_cloud_operation_does_not_touch_the_provider_credentials() {
    let mut screen = opened(CloudTokenState::Unset);
    settings(&mut screen).auth.say("kept message");
    let command = store(&mut screen);
    assert!(!settings(&mut screen).auth.busy());
    let (id, kind) = sent(&command);
    let mut failed = operation(
        &id,
        kind,
        OperationState::Failed {
            code: ErrorCode::StorageUnavailable,
        },
    );
    failed.message = Some("the credential store could not be used".into());
    screen.state_mut().feature.event(&done(failed));
    screen.run_steps(8);
    assert!(says(
        &screen,
        "The token was not stored: the credential store could not be used."
    ));
    assert!(!settings(&mut screen).auth.busy());
    assert_eq!(settings(&mut screen).auth.message(), "kept message");
}

// Given: a screen the core does not let near the token
// When: the state is read and a token is stored
// Then: the refusals are shown, nothing is asked again by itself and the field is empty
#[test]
fn a_refusal_is_shown_and_the_field_is_empty() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1000.0, 1000.0));
    let first = open(&mut screen);
    let reason = "the cloud token needs a verified local human";
    let denied = || refusal(Some(ErrorCode::PermissionDenied), reason);
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Err(denied())),
    );
    screen.run_steps(8);
    assert!(says(
        &screen,
        &format!("The token was not checked: {reason}.")
    ));
    assert!(cloud(asked(&mut screen)).is_empty());

    let command = store(&mut screen);
    answer(
        &mut screen,
        command.tag,
        FeatureReply::Command(Err(denied())),
    );
    screen.run_steps(8);
    assert!(says(
        &screen,
        &format!("The token was not stored: {reason}.")
    ));
    assert_eq!(field_value(&screen), "");
    assert!(!screen_text(&screen).contains(SENTINEL));
}
