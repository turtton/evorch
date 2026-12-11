use super::*;
use egui::accesskit::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use workbench_client::restart::view::refusal_advice;
use workbench_protocol::namespaces::lifecycle::restart::RestartRequest;
use workbench_protocol::{
    namespaces::lifecycle::{
        LifecycleReply, RestartPhase,
        restart::{
            AdminAuditDiagnostics, RestartManagementStatus, RestartPreAttemptRefusal,
            RestartRefusalReason, RestartReply, RestartStatus, RestartTarget, RestartTargets,
        },
    },
    wire::Revision,
};

struct Window {
    feature: RestartFeature,
    cache: crate::core_client::cache::Cache,
    selection: crate::core_client::features::Selection,
    frame: crate::core_client::features::FeatureFrame,
}

fn window(feature: RestartFeature) -> Harness<'static, Window> {
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(900.0, 900.0))
        .build_ui_state(
            |ui, window: &mut Window| {
                let Window {
                    feature,
                    cache,
                    selection,
                    frame,
                } = window;
                let mut context = FeatureContext {
                    data: &mut crate::core_client::features::data::DataInbox::default(),
                    feature: FeatureId::Restart,
                    view: crate::core_client::features::FeatureView {
                        reads_held: false,
                        connected: true,
                        capabilities: &[],
                        cache,
                        selection,
                    },
                    frame,
                };
                feature.render(ui, &mut context);
            },
            Window {
                feature,
                cache: Default::default(),
                selection: Default::default(),
                frame: Default::default(),
            },
        )
}

fn lifecycle(reply: RestartReply) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Lifecycle(LifecycleReply::Restart(reply))))
}

fn targets() -> FeatureReply {
    lifecycle(RestartReply::Targets(RestartTargets {
        core_epoch: InstanceEpoch(7),
        revision: Revision(1),
        targets: vec![RestartTarget {
            id: AdminId::new("current").unwrap(),
            revision: Revision(11),
        }],
        truncated: false,
    }))
}

fn status() -> FeatureReply {
    status_with(None)
}

fn status_with(refusal: Option<RestartPreAttemptRefusal>) -> FeatureReply {
    lifecycle(RestartReply::Status(Box::new(RestartManagementStatus {
        audit: AdminAuditDiagnostics::default(),
        core_epoch: InstanceEpoch(7),
        status: RestartStatus {
            restart_id: None,
            phase: RestartPhase::Running,
            revision: 1,
            blockers: vec![],
            blocker_total: 0,
            blocker_omitted: 0,
            active_producers: 0,
            cancel_reason: None,
        },
        diagnostic: None,
        resolving: None,
        refusal,
    })))
}

fn has_cjk(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}'))
}

fn assert_english(window: &Harness<'static, Window>) {
    for node in window.root().children_recursive() {
        let node = node.accesskit_node();
        for text in [node.label(), node.value()].into_iter().flatten() {
            let text = text.to_string();
            assert!(!has_cjk(&text), "{text}");
        }
    }
}

#[test]
fn the_panel_and_its_confirmation_read_in_english() {
    let mut feature = RestartFeature::default();
    feature.reply(1, targets());
    feature.reply(2, status());
    let mut window = window(feature);
    window.run_steps(2);
    assert!(
        window
            .query_by_label("Status: Running (revision 1)")
            .is_some()
    );
    assert_english(&window);

    window.get_by_label("Restart core…").click();
    window.run_steps(2);
    assert!(
        window
            .query_by_label_contains("Restart the core (target current, core epoch 7)")
            .is_some()
    );
    assert!(window.query_by_label("Restart now").is_some());
    assert_english(&window);

    window.get_by_label("Cancel").click();
    window.run_steps(2);
    assert!(window.state().feature.panel.confirming().is_none());
    assert!(window.query_by_label("Restart now").is_none());
    assert!(window.query_by_label("Restart core…").is_some());
}

#[test]
fn confirmed_restart_sends_the_selected_registered_id_only() {
    use crate::core_client::features::FeatureRequest;
    for (selected, revision) in [("fixed-id", 21), ("command-id", 31)] {
        let catalog = |include_selected| {
            lifecycle(RestartReply::Targets(RestartTargets {
                core_epoch: InstanceEpoch(7),
                revision: Revision(12),
                targets: [("current", 11), ("fixed-id", 21), ("command-id", 31)]
                    .into_iter()
                    .filter(|(id, _)| include_selected || *id != selected)
                    .map(|(id, revision)| RestartTarget {
                        id: AdminId::new(id).unwrap(),
                        revision: Revision(revision),
                    })
                    .collect(),
                truncated: false,
            }))
        };
        let mut feature = RestartFeature::default();
        feature.reply(1, catalog(true));
        feature.reply(2, status());
        let mut window = window(feature);
        window.run_steps(2);
        let combo = window.get_by_role(Role::ComboBox);
        assert_eq!(combo.accesskit_node().value().as_deref(), Some("current"));
        combo.click();
        window.run_steps(3);
        window.get_by_role_and_label(Role::Button, selected).click();
        window.run_steps(3);
        window.get_by_label("Restart core…").click();
        window.run_steps(2);
        assert!(
            window
                .query_by_label_contains(&format!("target {selected}, core epoch 7"))
                .is_some()
        );

        window.state_mut().feature.reply(3, catalog(false));
        window.run_steps(2);
        assert!(window.query_by_label("Restart now").is_none());
        assert_eq!(window.state().feature.panel.selected().id(), selected);
        assert!(window.state().frame.actions.is_empty());

        window.state_mut().feature.reply(4, catalog(true));
        window.run_steps(2);
        window.get_by_label("Restart core…").click();
        window.run_steps(2);
        window.get_by_label("Restart now").click();
        window.run_steps(2);
        let [action] = window.state().frame.actions.as_slice() else {
            panic!("expected just one command");
        };
        let FeatureRequest::Command(command) = &action.request else {
            panic!("expected the confirmed request");
        };
        let Command::Lifecycle(LifecycleCommand::Restart(RestartCommand::Request(
            RestartRequest::Planned(request),
        ))) = command
        else {
            panic!("{command:?}");
        };
        assert!(request.confirmed);
        let binding = serde_json::to_value(&request.binding).unwrap();
        assert_eq!(
            binding,
            serde_json::json!({
                "target_id": selected,
                "expected_core_epoch": "7",
                "target_revision": revision.to_string(),
                "operation_id": request.binding.operation_id.as_str(),
                "interrupt_on_timeout": false,
            })
        );
    }
}

fn restart_command_sent(action: &crate::core_client::features::FeatureAction) -> bool {
    use crate::core_client::features::FeatureRequest;
    matches!(
        action.request,
        FeatureRequest::Command(Command::Lifecycle(LifecycleCommand::Restart(
            RestartCommand::Request(RestartRequest::Planned(_,))
        )))
    )
}

/// Confirm a restart, answer it with `refused` and show the result. The
/// refusal arrives the way the connection hands it over, and nothing is sent
/// again by itself.
fn refused_restart(
    code: workbench_protocol::errors::ErrorCode,
    message: &str,
    reason: RestartRefusalReason,
) -> Harness<'static, Window> {
    use workbench_client::ClientError;
    use workbench_protocol::errors::{ErrorDetails, RetryAdvice, WorkbenchError};
    let mut feature = RestartFeature::default();
    feature.reply(1, targets());
    feature.reply(2, status());
    let mut window = window(feature);
    window.run_steps(2);
    window.get_by_label("Restart core…").click();
    window.run_steps(2);
    window.get_by_label("Restart now").click();
    window.run_steps(2);
    let sent: Vec<u64> = window
        .state()
        .frame
        .actions
        .iter()
        .filter(|action| restart_command_sent(action))
        .map(|action| action.tag)
        .collect();
    assert_eq!(sent.len(), 1, "the confirmed restart is sent once");

    window.state_mut().frame.actions.clear();
    let refused = ClientError::Server(
        WorkbenchError::new(code, message, RetryAdvice::Never)
            .with_details(ErrorDetails::RestartRefusal { reason }),
    );
    window.state_mut().feature.reply(
        sent[0],
        FeatureReply::Command(Err(crate::core_client::connection::feature_error(&refused))),
    );
    window.run_steps(3);
    assert_english(&window);
    assert!(!window.state().feature.panel.restart_in_flight());
    assert!(
        window.state().frame.actions.iter().all(|action| !matches!(
            action.request,
            crate::core_client::features::FeatureRequest::Command(_)
        )),
        "a refused restart is not sent again, and nothing is stopped, by itself"
    );
    assert!(window.query_by_label("Restart core…").is_some());
    window
}

#[test]
fn a_protocol_mismatch_refusal_is_shown_as_the_notice_alone() {
    const NOTICE: &str = "Workbench protocol mismatch: running core v2, restart target v3. A cold restart is required. Cleanly stop the running core, wait for it to exit, then cold-start the target build.";
    let window = refused_restart(
        workbench_protocol::errors::ErrorCode::InvalidRequest,
        NOTICE,
        RestartRefusalReason::TargetExecutableChanged,
    );
    assert!(window.query_by_label(NOTICE).is_some());
    let generic = refusal_advice(RestartRefusalReason::TargetExecutableChanged);
    assert!(
        window.query_by_label_contains(generic).is_none(),
        "the confirmed sentence is not followed by the conditional advice"
    );
}

#[test]
fn an_incompatible_target_is_told_to_cold_restart_only_if_the_versions_differ() {
    let window = refused_restart(
        workbench_protocol::errors::ErrorCode::InvalidRequest,
        "restart target executable or handoff format is incompatible",
        RestartRefusalReason::TargetExecutableChanged,
    );
    let advice = refusal_advice(RestartRefusalReason::TargetExecutableChanged);
    assert!(window.query_by_label_contains(advice).is_some());
}

#[test]
fn other_refusals_are_not_told_to_cold_restart() {
    let window = refused_restart(
        workbench_protocol::errors::ErrorCode::InvalidRequest,
        "the resolver printed nothing usable",
        RestartRefusalReason::ResolutionOutputInvalid,
    );
    let advice = refusal_advice(RestartRefusalReason::ResolutionOutputInvalid);
    assert!(window.query_by_label_contains(advice).is_some());
    assert!(window.query_by_label_contains("cold-start").is_none());
}

#[test]
fn a_resolver_refusal_in_the_status_is_shown_with_its_operation_and_advice() {
    let refusal = RestartPreAttemptRefusal {
        operation_id: AdminId::new("resolved-op").unwrap(),
        reason: RestartRefusalReason::TargetExecutableChanged,
    };
    let mut feature = RestartFeature::default();
    feature.reply(1, targets());
    feature.reply(2, status_with(Some(refusal.clone())));
    let mut window = window(feature);
    window.run_steps(2);
    assert!(
        window
            .query_by_label(&describe_pre_attempt_refusal(&refusal))
            .is_some()
    );
    assert!(window.query_by_label_contains("resolved-op").is_some());
    assert_english(&window);
    assert!(
        window.state().frame.actions.iter().all(|action| !matches!(
            action.request,
            crate::core_client::features::FeatureRequest::Command(_)
        )),
        "showing the refusal sends no command"
    );
}

// Given: a restart panel whose status is due, and a replacement of the cut under way
// When: the feature is maintained during the replacement, then after the install
// Then: nothing is asked meanwhile (the connection would refuse it as a lost connection); the
//       status is asked after the install
#[test]
fn the_status_is_asked_after_the_install_and_not_while_the_cut_is_replaced() {
    let mut feature = RestartFeature::default();
    feature.reset();
    let cache = crate::core_client::cache::Cache::default();
    let selection = crate::core_client::features::Selection::default();
    let mut pass = |reads_held: bool| {
        let mut frame = crate::core_client::features::FeatureFrame::default();
        let mut context = FeatureContext {
            data: &mut crate::core_client::features::data::DataInbox::default(),
            feature: FeatureId::Restart,
            view: crate::core_client::features::FeatureView {
                reads_held,
                connected: true,
                capabilities: &[Capability::Queries, Capability::SafeRestart],
                cache: &cache,
                selection: &selection,
            },
            frame: &mut frame,
        };
        let visibility = Visibility {
            available: true,
            expanded: false,
            minimized: false,
        };
        feature.maintain(&mut context, visibility);
        frame.actions
    };
    assert!(pass(true).is_empty(), "asked during the replacement");
    assert!(pass(true).is_empty(), "asked during the replacement");
    assert!(
        !pass(false).is_empty(),
        "the status is asked after the install"
    );
    assert!(pass(false).is_empty(), "asked twice");
}

#[test]
fn a_saved_config_file_makes_the_targets_be_read_again_and_other_settings_news_does_not() {
    use workbench_protocol::{
        events::UiEvent,
        namespaces::settings::{SettingsEvent, SettingsRevision},
    };
    let mut feature = RestartFeature {
        refresh_due: false,
        ..RestartFeature::default()
    };
    feature.event(&UiEvent::Settings(
        SettingsEvent::ProjectDiscordStatusChanged {
            project: workbench_protocol::ids::ProjectId::new("proj-1").unwrap(),
            revision: 1,
        },
    ));
    assert!(!feature.refresh_due, "not about the file");
    feature.event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
        revision: SettingsRevision::from_bytes(&[1; 32]),
        applied_revision: None,
    }));
    assert!(feature.refresh_due, "the file changed");
    assert!(
        feature.listens_to("settings") && feature.listens_to("lifecycle"),
        "the settings news must reach the feature"
    );
}
