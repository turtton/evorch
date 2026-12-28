//! A Codex (Sign in with ChatGPT) provider in the form: it has no address to enter, and while
//! its usage numbers cannot be read its stop rule says it cannot be judged and the form offers
//! the ChatGPT usage page.

use super::*;
use workbench_protocol::namespaces::diagnostics::{
    ProviderQuota, QuotaProvider, QuotaRouting, QuotaRoutingState, QuotaState, QuotaUsedRule,
};

fn codex_view() -> ProviderView {
    ProviderView {
        kind: ProviderKind::OpenaiCodex,
        base_url: String::new(),
        credential: CredentialRef::Keyring {
            service: "evorch".into(),
            account: "codex".into(),
        },
        quota_supported: true,
        show_quota: true,
        stop_at_quota_used_percent: Some(80),
        ..provider("codex")
    }
}

fn numbers_unavailable() -> ProviderQuota {
    ProviderQuota {
        profile: "codex".into(),
        provider: QuotaProvider::Codex,
        state: QuotaState::Unavailable,
        fetched_at_ms: None,
        windows: Vec::new(),
        issue: None,
        hidden_from_status_bar: false,
        routing: Some(QuotaRouting {
            waiting: 0,
            state: QuotaRoutingState::Undetermined,
            used: Some(QuotaUsedRule {
                threshold_percent: 80,
                state: QuotaRoutingState::Undetermined,
                used_basis_points: None,
            }),
            balance: None,
        }),
    }
}

/// The Providers section with the saved Codex provider selected and `quotas` as the footer
/// holds them.
fn opened(quotas: Vec<ProviderQuota>) -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(mut snapshot)))) =
        snapshot('a', 'a')
    else {
        unreachable!()
    };
    // Another provider comes first: the modal opens on it, and the Codex one is chosen after.
    snapshot.providers = vec![provider("local"), codex_view()];
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(snapshot)))),
    );
    screen.set_size(egui::vec2(1100.0, 1700.0));
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
        .set_quota_profiles(&quotas);
    open_modal(&mut screen, "Providers");
    // The Daybreak read of the Codex provider stays unanswered and its spinner keeps
    // repainting, so a fixed number of frames is drawn.
    screen.get_by_role_and_label(Role::Button, "codex").click();
    screen.run_steps(8);
    screen
}

// Given: a saved Codex provider with a quota-used rule, whose usage numbers could not be read
// When: its form is drawn
// Then: there is no Base URL field; the rule stays as typed and says it cannot be judged, and
//       the rule and the usage display each offer the ChatGPT usage page
#[test]
fn a_codex_rule_without_usage_numbers_cannot_be_judged_and_offers_the_usage_page() {
    let screen = opened(vec![numbers_unavailable()]);
    assert!(screen.query_by_label("Base URL").is_none());
    screen.get_by_label(
        "Can't judge: usage numbers unavailable. New runs are not stopped by this rule until usage can be read.",
    );
    screen.get_by_label("Usage numbers unavailable ·");
    assert_eq!(screen.query_all_by_label("Manage usage").count(), 2);
}

// Given: the same provider whose usage numbers were read
// When: its form is drawn / Then: nothing says they are unavailable and no usage link is added
#[test]
fn a_codex_rule_with_usage_numbers_adds_nothing() {
    let screen = opened(vec![ProviderQuota {
        state: QuotaState::Ready,
        routing: None,
        ..numbers_unavailable()
    }]);
    assert!(
        screen
            .query_all_by_label_contains("usage numbers unavailable")
            .next()
            .is_none()
    );
    assert!(screen.query_by_label("Manage usage").is_none());
}
