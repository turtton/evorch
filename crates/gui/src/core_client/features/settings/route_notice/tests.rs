use super::*;
use crate::core_client::features::execution::tests::{Screen, answer, asked};
use crate::core_client::features::settings::SettingsFeature;
use crate::core_client::features::settings::tests::{
    command_reply, completed, edit_provider, loaded, open_modal, provider_save, revision, view,
};
use crate::core_client::features::{FeatureAction, FeatureError, FeatureReply, FeatureRequest};
use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::{
    errors::ErrorCode,
    namespaces::settings::{
        SettingsOperationKind, SettingsOperationView, SettingsQuery, SettingsReply,
    },
    operation::OperationState,
    queries::{Query, QueryReply},
};

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

fn summary(added: u32, skipped: u32) -> Option<RouteAppendSummary> {
    Some(RouteAppendSummary {
        added,
        skipped,
        catalog_unavailable: false,
    })
}

fn skipped(reason: RouteEditSkipReason) -> RouteAppendSkipped {
    RouteAppendSkipped {
        scope: ReportScope::Default,
        route: Some("sol".into()),
        provider: Some("work".into()),
        models: vec!["a".into(), "b".into()],
        models_withheld: 2,
        reason,
        file: Some("/settings/routes.toml".into()),
    }
}

fn report(id: &str) -> RouteAppendReport {
    RouteAppendReport {
        operation_id: op(id),
        catalog_fetched_at: None,
        added: vec![RouteAppended {
            scope: ReportScope::Named("cheap".into()),
            route: Some("fast".into()),
            provider: Some("work".into()),
            model: Some("model-a".into()),
        }],
        skipped: vec![skipped(RouteEditSkipReason::IncludedFile)],
        omitted_added: 1,
        omitted_skipped: 2,
    }
}

/// The footer link and the notification alone.
fn drawn() -> Harness<'static, RouteNotices> {
    Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, notices: &mut RouteNotices| {
            notices.footer_link(ui);
            notices.show(&ui.ctx().clone());
        },
        RouteNotices::default(),
    )
}

fn has(screen: &Harness<'_, RouteNotices>, label: &str) -> bool {
    screen.query_all_by_label_contains(label).next().is_some()
}

fn end(
    screen: &mut Harness<'_, RouteNotices>,
    id: &str,
    provider: &str,
    routes: Option<RouteAppendSummary>,
) {
    screen.state_mut().sent(op(id), provider);
    screen.state_mut().ended(&op(id), routes);
    screen.run();
}

fn click(screen: &mut Harness<'_, RouteNotices>, label: &str) {
    screen.get_by_label(label).click();
    screen.run();
}

#[test]
fn the_counts_show_at_once_and_the_rows_behind_show_details() {
    let mut screen = drawn();
    end(&mut screen, "one", "work", summary(1, 3));

    assert!(has(&screen, "Provider 'work' saved"));
    assert!(has(&screen, "1 route updated, 3 skipped"));
    assert_eq!(screen.state_mut().take_read(), Some(op("one")));
    assert!(!has(&screen, "model-a"));

    click(&mut screen, "Show details");
    assert!(has(&screen, "Loading details"));
    screen
        .state_mut()
        .report_arrived(&op("one"), Some(report("one")));
    screen.run();

    assert!(has(
        &screen,
        "model-a on work to route fast (profile cheap) (last)"
    ));
    assert!(has(
        &screen,
        "a, b and 2 more on work was not added to route sol"
    ));
    assert!(has(&screen, "Defined in /settings/routes.toml"));
    assert!(has(&screen, "Edit that file."));
    assert!(has(&screen, "and 3 more"));
}

#[test]
fn closing_leaves_the_link_and_dismissing_ends_it() {
    let mut screen = drawn();
    end(&mut screen, "one", "work", summary(1, 0));

    click(&mut screen, "Close notification");
    assert!(!has(&screen, "Provider 'work' saved"));
    click(&mut screen, "Routes: 1 route updated, 0 skipped");
    assert!(has(&screen, "Provider 'work' saved"));
    assert!(has(&screen, "Loading details"));

    click(&mut screen, "Dismiss");
    assert!(!has(&screen, "Provider 'work' saved"));
    assert!(!has(&screen, "Routes:"));
}

#[test]
fn a_late_first_end_of_an_earlier_save_does_not_come_back_after_a_dismiss() {
    let mut screen = drawn();
    screen.state_mut().sent(op("old"), "first");
    end(&mut screen, "new", "second", summary(1, 0));
    click(&mut screen, "Dismiss");

    screen.state_mut().ended(&op("old"), summary(2, 0));
    screen.run();

    assert!(!has(&screen, "Provider"));
    assert!(!has(&screen, "Routes:"));
}

#[test]
fn a_replaced_notification_does_not_take_the_earlier_details_and_nothing_replaces_it() {
    let mut screen = drawn();
    end(&mut screen, "one", "first", summary(1, 0));
    end(&mut screen, "two", "second", summary(0, 1));
    screen
        .state_mut()
        .report_arrived(&op("one"), Some(report("one")));
    screen.run();
    click(&mut screen, "Show details");
    assert!(has(&screen, "Loading details"));
    assert!(!has(&screen, "model-a"));

    // Nothing to tell: what is shown stays.
    end(&mut screen, "three", "third", summary(0, 0));
    end(&mut screen, "four", "fourth", None);

    assert!(has(&screen, "Provider 'second' saved"));
    assert!(has(&screen, "0 routes updated, 1 skipped"));
}

#[test]
fn details_the_core_no_longer_has_leave_the_counts() {
    let mut screen = drawn();
    end(&mut screen, "one", "work", summary(1, 0));
    screen.state_mut().report_arrived(&op("one"), None);
    screen.run();
    click(&mut screen, "Show details");

    assert!(has(&screen, "1 route updated, 0 skipped"));
    assert!(has(&screen, "Details are no longer available"));
}

#[test]
fn a_save_without_the_catalog_says_the_routes_were_not_checked() {
    let mut screen = drawn();
    end(
        &mut screen,
        "one",
        "work",
        Some(RouteAppendSummary {
            catalog_unavailable: true,
            ..RouteAppendSummary::default()
        }),
    );

    assert!(has(
        &screen,
        "Routes were not checked: models.dev data is not available yet"
    ));
    assert!(has(&screen, "Routes: not checked"));
}

#[test]
fn a_reconnect_asks_again_only_for_details_not_yet_in() {
    let mut notices = RouteNotices::default();
    notices.sent(op("one"), "work");
    notices.ended(&op("one"), summary(1, 0));
    notices.take_read();

    notices.reconnected();
    assert_eq!(notices.take_read(), Some(op("one")));

    notices.report_arrived(&op("one"), Some(report("one")));
    notices.reconnected();
    assert_eq!(notices.take_read(), None);
}

#[test]
fn every_reason_has_its_words_and_remedy() {
    let words = |reason| {
        let row = skipped(reason);
        (reason_text(&row), remedy(reason))
    };
    let routing = Some("Add the model in the Routing tab.");
    for (reason, text, fix) in [
        (
            RouteEditSkipReason::IncludedFile,
            "Defined in /settings/routes.toml",
            Some("Edit that file."),
        ),
        (
            RouteEditSkipReason::NameConflict,
            "Route 'sol' is also defined in another layer",
            routing,
        ),
        (
            RouteEditSkipReason::UneditableForm,
            "This route's TOML form cannot be extended automatically",
            routing,
        ),
        (
            RouteEditSkipReason::SeveralModelsMatch,
            "Several models of work match (a, b and 2 more)",
            Some("Choose one in the Routing tab."),
        ),
        (
            RouteEditSkipReason::CandidateLimit,
            "Route 'sol' already has 32 candidates",
            None,
        ),
        (
            RouteEditSkipReason::SizeLimit,
            "Adding it would make config.toml or the Routing screen too large",
            None,
        ),
        (
            RouteEditSkipReason::ConfigChanged,
            "An included file changed while saving, so this route was not updated",
            // Saving the provider again enables nothing new, so it is not suggested.
            Some("Check the route in the Routing tab and add the model there if needed."),
        ),
    ] {
        assert_eq!(words(reason), (text.to_owned(), fix), "{reason:?}");
    }
}

#[test]
fn names_that_were_withheld_are_marked_hidden() {
    let row = RouteAppendSkipped {
        scope: ReportScope::Withheld,
        route: None,
        provider: None,
        models: vec![],
        models_withheld: 1,
        reason: RouteEditSkipReason::IncludedFile,
        file: None,
    };

    assert_eq!(
        skipped_text(&row),
        "(hidden) on (hidden) was not added to route (hidden) (profile (hidden))"
    );
    assert_eq!(reason_text(&row), "Defined in (hidden)");
}

/// Sends the edited `local` provider, and the end the core answers with.
fn save_local(
    screen: &mut Harness<'static, Screen>,
    state: OperationState,
) -> (u64, SettingsOperationView) {
    edit_provider(screen);
    screen.get_by_label("Save").click();
    let sent = asked(screen);
    let save = provider_save(&sent[0]);
    let mut ended = view(
        &save.operation_id,
        SettingsOperationKind::SaveProvider,
        state,
    );
    ended.revision = Some(revision('b'));
    ended.route_append = summary(1, 3);
    (sent[0].tag, ended)
}

/// The reads of route reports among what was asked.
fn report_reads(actions: &[FeatureAction]) -> Vec<(u64, OperationId)> {
    actions
        .iter()
        .filter_map(|action| match &action.request {
            FeatureRequest::Query(Query::Settings(SettingsQuery::GetRouteAppendReport {
                operation_id,
            })) => Some((action.tag, operation_id.clone())),
            _ => None,
        })
        .collect()
}

fn feature<'a>(screen: &'a mut Harness<'static, Screen>) -> &'a mut SettingsFeature {
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
}

#[test]
fn a_provider_save_is_told_once_however_often_its_end_arrives() {
    let mut screen = loaded('a');
    open_modal(&mut screen, "Providers");
    let (tag, ready) = save_local(&mut screen, OperationState::Ready);

    screen.state_mut().feature.event(&completed(ready.clone()));
    screen.run_steps(2);
    let reads = report_reads(&asked(&mut screen));
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].1, ready.operation.operation_id);
    screen.get_by_label_contains("1 route updated, 3 skipped. Skipped routes");
    screen.get_by_label("Provider 'local' saved");

    answer(
        &mut screen,
        reads[0].0,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::RouteAppendReport(
            Box::new(report(ready.operation.operation_id.as_str())),
        )))),
    );
    screen.get_by_label("Show details").click();
    screen.run_steps(4);
    screen.get_by_label_contains("Defined in /settings/routes.toml");

    screen.get_by_label("Dismiss").click();
    screen.run_steps(4);
    // The command reply and a second event carry the same end.
    answer(&mut screen, tag, command_reply(ready.clone()));
    screen.state_mut().feature.event(&completed(ready));
    screen.run_steps(2);

    assert!(screen.query_by_label("Provider 'local' saved").is_none());
    assert!(screen.query_by_label_contains("Routes:").is_none());
    assert!(report_reads(&asked(&mut screen)).is_empty());
}

#[test]
fn a_save_that_ends_after_the_modal_closed_or_was_not_applied_is_still_told() {
    for state in [
        OperationState::Ready,
        OperationState::Failed {
            code: ErrorCode::Internal,
        },
    ] {
        let mut screen = loaded('a');
        open_modal(&mut screen, "Providers");
        let (_, ended) = save_local(&mut screen, state);
        feature(&mut screen).close_modal();
        screen.run_steps(2);

        screen.state_mut().feature.event(&completed(ended));
        screen.run_steps(4);

        screen.get_by_label("Provider 'local' saved");
        let reads = report_reads(&asked(&mut screen));
        assert_eq!(reads.len(), 1, "{state:?}");
        answer(
            &mut screen,
            reads[0].0,
            FeatureReply::Query(Err(FeatureError {
                code: Some(ErrorCode::NotFound),
                message: "gone".into(),
                outcome_unknown: false,
                retry: None,
                restart_refusal: None,
            })),
        );
        screen.get_by_label("Show details").click();
        screen.run_steps(4);
        screen.get_by_label("Details are no longer available");

        open_modal(&mut screen, "Providers");
        screen.get_by_label("Routes: 1 route updated, 3 skipped");
    }
}
