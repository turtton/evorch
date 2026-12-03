use super::*;
use crate::core_client::features::{FeatureRequest, execution::tests::screen_with_capabilities};
use workbench_protocol::namespaces::settings::{
    InitialRoutingPreview, InitialRoutingRow, InitialRoutingStatus, PrepareInitialRouting,
    ResolveInitialRouting,
};

fn saved_screen(capable: bool) -> Harness<'static, Screen> {
    let mut screen = if capable {
        let mut screen = screen_with_capabilities(
            Box::<SettingsFeature>::default(),
            None,
            &[
                Capability::Queries,
                Capability::Commands,
                Capability::SafeRestart,
            ],
        );
        let tag = asked(&mut screen)[0].tag;
        answer(&mut screen, tag, snapshot('a', 'a'));
        screen
    } else {
        loaded('a')
    };
    open_modal(&mut screen, "Providers");
    save_edited_provider(&mut screen);
    screen
}

fn snapshot_reply(screen: &mut Harness<'static, Screen>, reply: FeatureReply) {
    let actions = settings_asked(screen);
    assert_eq!(actions.len(), 1);
    assert!(matches!(
        query_of(&actions[0]),
        Query::Settings(SettingsQuery::GetSettingsSnapshot {})
    ));
    answer(screen, actions[0].tag, reply);
    screen.run();
}

fn absent(screen: &Harness<'static, Screen>, label: &str) {
    assert!(screen.query_by_label(label).is_none(), "unexpected {label}");
}

#[test]
fn saved_provider_offers_review_only_with_a_fresh_applied_snapshot() {
    for manual_reload in [true, false] {
        let mut screen = saved_screen(false);
        absent(&screen, "Review initial routing");
        snapshot_reply(
            &mut screen,
            snapshot('b', if manual_reload { 'a' } else { 'b' }),
        );
        assert!(
            settings_asked(&mut screen).is_empty(),
            "the provider save did not send Reload models"
        );
        if manual_reload {
            absent(&screen, "Review initial routing");
            screen.get_by_label("Reload models").click();
            let sent = settings_asked(&mut screen);
            assert_eq!(sent.len(), 1);
            let SettingsCommand::ReloadModels(reload) = settings_command(&sent[0]) else {
                panic!("expected reload");
            };
            let mut ready = view(
                &reload.operation_id,
                SettingsOperationKind::ReloadModels,
                OperationState::Ready,
            );
            ready.revision = Some(revision('b'));
            answer(&mut screen, sent[0].tag, command_reply(ready));
            screen.run();
            absent(&screen, "Review initial routing");
            snapshot_reply(&mut screen, snapshot('b', 'b'));
        }
        screen.get_by_label("Review initial routing");
    }
}

fn preview(screen: &mut Harness<'static, Screen>, restart: bool, conflict: bool) -> OperationId {
    screen.get_by_label("Review initial routing").click();
    let sent = settings_asked(screen);
    assert_eq!(sent.len(), 1);
    let SettingsCommand::PrepareInitialRouting(PrepareInitialRouting {
        operation_id,
        expected_revision,
        provider,
    }) = settings_command(&sent[0])
    else {
        panic!("expected preparation");
    };
    assert_eq!(expected_revision, &revision('b'));
    assert_eq!(provider, "local");
    answer(
        screen,
        sent[0].tag,
        command_reply(view(
            operation_id,
            SettingsOperationKind::PrepareInitialRouting,
            OperationState::Ready,
        )),
    );
    let reads = settings_asked(screen);
    assert_eq!(reads.len(), 1);
    assert!(
        matches!(query_of(&reads[0]), Query::Settings(SettingsQuery::GetInitialRoutingPreview { operation_id: id }) if id == operation_id)
    );
    answer(
        screen,
        reads[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(
            SettingsReply::InitialRoutingPreview(InitialRoutingPreview {
                prepare_id: operation_id.clone(),
                revision: revision('b'),
                destination: "/fixture/config.toml".into(),
                provider: "local".into(),
                default_model: "m".into(),
                started_without_providers: restart,
                rows: vec![
                    InitialRoutingRow {
                        role: "worker".into(),
                        before: "Undefined".into(),
                        after: "routing.routes.worker = [{ profile = \"local\" }]".into(),
                        reason: "Uses the default model.".into(),
                        status: InitialRoutingStatus::Add,
                    },
                    InitialRoutingRow {
                        role: "reviewer".into(),
                        before: "Unresolved".into(),
                        after: "Unchanged".into(),
                        reason: "Keep the existing assignment.".into(),
                        status: if conflict {
                            InitialRoutingStatus::Conflict
                        } else {
                            InitialRoutingStatus::Keep
                        },
                    },
                ],
                problems: vec![],
            }),
        ))),
    );
    screen.run();
    operation_id.clone()
}

fn approve(
    screen: &mut Harness<'static, Screen>,
    prepare: &OperationId,
    failure: bool,
    written: bool,
) {
    screen.get_by_label("Approve and save").click();
    let sent = settings_asked(screen);
    assert_eq!(sent.len(), 1);
    let SettingsCommand::ResolveInitialRouting(ResolveInitialRouting {
        operation_id,
        prepare_id,
        approved,
    }) = settings_command(&sent[0])
    else {
        panic!("expected resolution");
    };
    assert_eq!(prepare_id, prepare);
    assert!(*approved);
    let state = if failure {
        OperationState::Failed {
            code: ErrorCode::Internal,
        }
    } else {
        OperationState::Ready
    };
    let mut finished = view(
        operation_id,
        SettingsOperationKind::ResolveInitialRouting,
        state,
    );
    finished.revision = written.then(|| revision('c'));
    finished.message = failure.then(|| "Fixture reload failure".into());
    answer(screen, sent[0].tag, command_reply(finished));
    screen.run();
}

fn assert_english(screen: &Harness<'static, Screen>) {
    assert!(
        screen
            .query_all_by(|node| node.label().is_some_and(|label| label
                .chars()
                .any(|c| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}'))))
            .next()
            .is_none()
    );
}

#[test]
fn review_shows_diff_conflicts_and_later_only_declines() {
    let mut screen = saved_screen(false);
    snapshot_reply(&mut screen, snapshot('b', 'b'));
    let prepared = preview(&mut screen, false, true);
    screen.get_by_label("Write to: /fixture/config.toml");
    screen.get_by_label("Provider: local · Default model: m");
    screen.get_by_label("Routes to add");
    screen.get_by_label("Conflicts requiring manual changes");
    assert!(
        screen
            .get_by_label("Approve and save")
            .accesskit_node()
            .is_disabled()
    );
    assert_english(&screen);
    screen.get_by_label("Later").click();
    let sent = settings_asked(&mut screen);
    assert_eq!(sent.len(), 1);
    assert!(
        matches!(settings_command(&sent[0]), SettingsCommand::ResolveInitialRouting(command) if !command.approved && command.prepare_id == prepared)
    );
}

#[test]
fn routing_completion_uses_applied_revision_and_only_emits_existing_restart_intent() {
    for (restart, capable) in [(true, true), (true, false), (false, true)] {
        let mut screen = saved_screen(capable);
        snapshot_reply(&mut screen, snapshot('b', 'b'));
        let prepared = preview(&mut screen, restart, false);
        approve(&mut screen, &prepared, false, true);
        absent(&screen, "Restart now");
        snapshot_reply(&mut screen, snapshot('c', 'c'));
        screen.get_by_label("Initial routing applied");
        assert_english(&screen);
        if restart && capable {
            screen.get_by_label("Restart now").click();
            let actions = asked(&mut screen);
            assert!(
                actions
                    .iter()
                    .all(|a| !matches!(a.request, FeatureRequest::Command(_)))
            );
            let state = screen.state_mut();
            assert_eq!(state.frame.settings.len(), 1);
            assert!(matches!(
                state.frame.settings[0],
                SettingsIntent::RestartCore
            ));
            assert!(
                state
                    .feature
                    .as_settings_mut()
                    .unwrap()
                    .modal_tab()
                    .is_none()
            );
        } else {
            absent(&screen, "Restart now");
        }
    }
}

#[test]
fn written_failure_retries_only_reload_and_prewrite_failure_does_not() {
    for written in [false, true] {
        let mut screen = saved_screen(true);
        snapshot_reply(&mut screen, snapshot('b', 'b'));
        let prepared = preview(&mut screen, true, false);
        approve(&mut screen, &prepared, true, written);
        snapshot_reply(
            &mut screen,
            if written {
                snapshot_of('c', None, Some("Fixture reload failure"))
            } else {
                snapshot('b', 'b')
            },
        );
        absent(&screen, "Restart now");
        assert_english(&screen);
        if !written {
            absent(&screen, "Reload models");
            continue;
        }
        screen.get_by_label(
            "The file was saved, but applying it to the running core could not be confirmed.",
        );
        screen.get_by_label("Reload models").click();
        let sent = settings_asked(&mut screen);
        assert_eq!(sent.len(), 1);
        let SettingsCommand::ReloadModels(reload) = settings_command(&sent[0]) else {
            panic!("not reload");
        };
        let mut ready = view(
            &reload.operation_id,
            SettingsOperationKind::ReloadModels,
            OperationState::Ready,
        );
        ready.revision = Some(revision('c'));
        answer(&mut screen, sent[0].tag, command_reply(ready));
        absent(&screen, "Restart now");
        snapshot_reply(&mut screen, snapshot('c', 'c'));
        screen.get_by_label("Restart now");
    }
}

#[test]
fn closing_review_does_not_write_and_reconnect_discards_the_preview() {
    for reconnect in [false, true] {
        let mut screen = saved_screen(true);
        snapshot_reply(&mut screen, snapshot('b', 'b'));
        preview(&mut screen, true, false);
        if reconnect {
            screen.state_mut().feature.reset();
            screen.run();
            snapshot_reply(&mut screen, snapshot('b', 'b'));
        } else {
            // Escape is the Settings modal close, not a Resolve command.
            screen.key_press(egui::Key::Escape);
            screen.run();
        }
        absent(&screen, "Approve and save");
        assert!(
            settings_asked(&mut screen)
                .iter()
                .all(|action| !matches!(action.request, FeatureRequest::Command(_)))
        );
    }
}

#[test]
fn lost_approval_reply_is_recovered_by_query_without_resending_it() {
    let mut screen = saved_screen(true);
    snapshot_reply(&mut screen, snapshot('b', 'b'));
    preview(&mut screen, true, false);
    screen.get_by_label("Approve and save").click();
    let sent = settings_asked(&mut screen);
    let SettingsCommand::ResolveInitialRouting(resolve) = settings_command(&sent[0]) else {
        panic!("expected resolution");
    };
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("lost reply"))),
    );
    let requests = settings_asked(&mut screen);
    assert_eq!(requests.len(), 1);
    assert!(
        matches!(query_of(&requests[0]), Query::Settings(SettingsQuery::GetSettingsOperation { operation_id }) if operation_id == &resolve.operation_id)
    );
    let mut ready = view(
        &resolve.operation_id,
        SettingsOperationKind::ResolveInitialRouting,
        OperationState::Ready,
    );
    ready.revision = Some(revision('c'));
    answer(
        &mut screen,
        requests[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Operation(ready)))),
    );
    absent(&screen, "Restart now");
    snapshot_reply(&mut screen, snapshot('c', 'c'));
    screen.get_by_label("Restart now");
}
