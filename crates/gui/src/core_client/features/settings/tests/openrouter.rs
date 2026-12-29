//! An OpenRouter provider in the form: added with an API key and an optional Management key,
//! edited with the Management key kept, replaced or removed, and the balance its reading names
//! (the account balance, what the key limit has left, or nothing) that the balance rule is
//! judged on.

use super::*;
use workbench_protocol::namespaces::diagnostics::{
    ProviderQuota, QuotaProvider, QuotaState, QuotaWindow,
};
use workbench_protocol::namespaces::settings::{OpenaiCompatibleKind, ProviderInput};

const URL: &str = "https://openrouter.example.test/api/v1";
const API_KEY: &str = "test-openrouter-api-key";
const MANAGEMENT_KEY: &str = "test-openrouter-management-key";
const BALANCE: &str = "Stop new runs when balance is below";
const MANAGEMENT: &str = "Management key";

fn keyring(account: &str) -> CredentialRef {
    CredentialRef::Keyring {
        service: "evorch".into(),
        account: account.into(),
    }
}

fn view_with(management: Option<CredentialRef>, usd: Option<u32>) -> ProviderView {
    ProviderView {
        kind: ProviderKind::Openrouter,
        base_url: "https://openrouter.ai/api/v1".into(),
        credential: CredentialRef::Env {
            var: "OPENROUTER_API_KEY".into(),
        },
        quota_supported: true,
        show_quota: true,
        stop_below_balance_usd: usd,
        management_credential: management,
        ..provider("or")
    }
}

fn window(id: &str, usage: &str) -> QuotaWindow {
    QuotaWindow {
        id: id.into(),
        label: id.into(),
        remaining_basis_points: None,
        resets_at_ms: None,
        duration_seconds: None,
        usage_label: Some(usage.into()),
    }
}

fn reading(windows: Vec<QuotaWindow>) -> ProviderQuota {
    ProviderQuota {
        profile: "or".into(),
        provider: QuotaProvider::Openrouter,
        state: QuotaState::Ready,
        fetched_at_ms: Some(1),
        windows,
        issue: None,
        hidden_from_status_bar: false,
        routing: None,
    }
}

/// The Providers section over a snapshot that holds `view`, with `quotas` as the footer holds
/// them, and `view` selected.
fn opened(view: ProviderView, quotas: Vec<ProviderQuota>) -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(mut snapshot)))) =
        snapshot('a', 'a')
    else {
        unreachable!()
    };
    snapshot.providers = vec![view];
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
    select_provider(&mut screen, "or");
    screen
}

fn type_management_key(screen: &mut Harness<'static, Screen>, text: &str) {
    screen
        .get_by_role_and_label(Role::PasswordInput, MANAGEMENT)
        .scroll_to_me();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::PasswordInput, MANAGEMENT)
        .focus();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::PasswordInput, MANAGEMENT)
        .type_text(text);
    screen.run_steps(4);
}

fn save_and_read(screen: &mut Harness<'static, Screen>) -> SaveProvider {
    screen.get_by_label("Save").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Save").click();
    let mut saves: Vec<_> = settings_asked(screen)
        .iter()
        .filter(|action| matches!(settings_command(action), SettingsCommand::SaveProvider(_)))
        .map(provider_save)
        .collect();
    assert_eq!(saves.len(), 1, "one Save, one command");
    saves.remove(0)
}

fn compatible(save: &SaveProvider) -> (OpenaiCompatibleKind, &Option<CredentialRef>, Option<u32>) {
    let ProviderInput::OpenaiCompatible {
        kind,
        management_credential,
        stop_below_balance_usd,
        ..
    } = &save.provider
    else {
        panic!("an API-key provider was expected");
    };
    (*kind, management_credential, *stop_below_balance_usd)
}

/// Scrolls the balance rule and the line under it (what it is judged on) into view and saves the
/// frame.
fn capture_at_balance_rule(screen: &mut Harness<'static, Screen>, name: &str) {
    if std::env::var_os("EVORCH_CORE_CLIENT_CAPTURE").is_none() {
        return;
    }
    crate::theme::install(&screen.ctx);
    screen.run_steps(6);
    screen
        .get_by_role_and_label(Role::TextInput, BALANCE)
        .scroll_to_me();
    screen.run_steps(4);
    for text in [
        "Judged on: account balance",
        "Judged on: key limit remaining",
    ] {
        if let Some(note) = screen.query_all_by_label(text).next() {
            note.scroll_to_me();
        }
    }
    if let Some(note) = screen
        .query_all_by_label_contains("no account balance or key limit is available")
        .next()
    {
        note.scroll_to_me();
    }
    screen.run_steps(6);
    capture_themed(screen, name);
}

fn retype_balance(screen: &mut Harness<'static, Screen>, text: &str) {
    use egui::{Key, Modifiers};
    screen
        .get_by_role_and_label(Role::TextInput, BALANCE)
        .scroll_to_me();
    screen.run_steps(4);
    screen
        .get_by_role_and_label(Role::TextInput, BALANCE)
        .focus();
    screen.run_steps(2);
    screen.key_press_modifiers(Modifiers::COMMAND, Key::A);
    screen.run_steps(2);
    screen
        .get_by_role_and_label(Role::TextInput, BALANCE)
        .type_text(text);
    screen.run_steps(4);
}

/// A new OpenRouter form with its API key typed.
fn new_form_with_api_key() -> Harness<'static, Screen> {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    add_provider(&mut screen, "OpenRouter");
    first_key(&screen).scroll_to_me();
    screen.run_steps(4);
    first_key(&screen).focus();
    screen.run_steps(4);
    first_key(&screen).type_text(API_KEY);
    screen.run_steps(4);
    screen
}

// Given: the Add menu
// When: OpenRouter is added
// Then: the address is the template's and cannot be typed over, and the Management key is
//       offered as optional
#[test]
fn the_openrouter_form_has_a_fixed_address_and_an_optional_management_key() {
    let mut screen = loaded('a');
    screen.set_size(egui::vec2(1100.0, 1700.0));
    open_modal(&mut screen, "Providers");
    add_provider(&mut screen, "OpenRouter");
    assert!(
        screen.query_all_by_value(URL).next().is_some(),
        "the address is the template's"
    );
    screen.get_by_label("Optional. Used only to read the account credit balance.");
    capture_themed(&mut screen, "openrouter-form-add");
    screen
        .get_by_role_and_label(Role::TextInput, "Base URL")
        .type_text("x");
    screen.run_steps(4);
    let typed_base_url = screen
        .state_mut()
        .feature
        .as_settings_mut()
        .and_then(|feature| feature.form.as_ref())
        .map(|form| form.base_url.clone());
    assert_eq!(typed_base_url.as_deref(), Some(URL), "the address is fixed");
}

// Given: a new OpenRouter form with its API key typed
// When: it is saved with and without a Management key
// Then: without one nothing of a Management key is sent; with one the save carries it and names a
//       keychain entry for the core to pick
#[test]
fn an_openrouter_provider_is_saved_with_its_key_and_an_optional_management_key() {
    let mut screen = new_form_with_api_key();
    let save = save_and_read(&mut screen);
    assert_eq!(save.api_key.as_ref().map(|key| key.expose()), Some(API_KEY));
    assert!(save.management_key.is_none());
    assert_eq!(
        compatible(&save),
        (OpenaiCompatibleKind::Openrouter, &None, None)
    );

    let mut screen = new_form_with_api_key();
    type_management_key(&mut screen, MANAGEMENT_KEY);
    let save = save_and_read(&mut screen);
    assert_eq!(save.api_key.as_ref().map(|key| key.expose()), Some(API_KEY));
    assert_eq!(
        save.management_key.as_ref().map(|key| key.expose()),
        Some(MANAGEMENT_KEY)
    );
    assert_eq!(
        compatible(&save),
        (OpenaiCompatibleKind::Openrouter, &Some(keyring("")), None)
    );
}

// Given: a saved OpenRouter provider with a stored Management key
// When: another setting is changed and saved, then the key is removed, then another is typed
// Then: the first save names the reference it was opened with and sends no key, the second names
//       none, and the third names a keychain entry for the core to pick and carries the key
#[test]
fn a_saved_management_key_is_kept_removed_or_replaced_by_the_form() {
    let stored = keyring("evorch-00000000000000000000000000000001");
    let mut screen = opened(view_with(Some(stored.clone()), None), Vec::new());
    edit_provider(&mut screen);
    let save = save_and_read(&mut screen);
    assert_eq!(save.original_name.as_deref(), Some("or"));
    assert!(save.management_key.is_none());
    assert_eq!(compatible(&save).1, &Some(stored.clone()));

    let mut screen = opened(view_with(Some(stored), None), Vec::new());
    screen.get_by_label("Remove Management key").scroll_to_me();
    screen.run_steps(4);
    screen.get_by_label("Remove Management key").click();
    screen.run_steps(4);
    let save = save_and_read(&mut screen);
    assert!(save.management_key.is_none());
    assert_eq!(compatible(&save).1, &None);

    let mut screen = opened(
        view_with(
            Some(keyring("evorch-00000000000000000000000000000001")),
            None,
        ),
        Vec::new(),
    );
    type_management_key(&mut screen, MANAGEMENT_KEY);
    let save = save_and_read(&mut screen);
    assert_eq!(
        save.management_key.as_ref().map(|key| key.expose()),
        Some(MANAGEMENT_KEY)
    );
    assert_eq!(compatible(&save).1, &Some(keyring("")));
}

// Given: an OpenRouter provider read with each of the three readings
// When: its form is opened
// Then: it shows the account balance or the key limit (said not to be the account balance) in whole
//       dollars, or a dash, and the balance rule says what it is judged on; with nothing read the
//       field is off
#[test]
fn the_form_shows_what_the_balance_is_read_from_in_whole_dollars() {
    let account = reading(vec![window("balance", "$12.40 remaining")]);
    let mut screen = opened(view_with(None, Some(5)), vec![account]);
    capture_themed(&mut screen, "openrouter-form-account-balance-reading");
    capture_at_balance_rule(&mut screen, "openrouter-form-account-balance-rule");
    screen.get_by_label("Account balance");
    screen.get_by_label("$12");
    assert!(screen.query_all_by_label("$12.40").next().is_none());
    screen.get_by_label("Judged on: account balance");
    assert!(
        !screen
            .get_by_role_and_label(Role::TextInput, BALANCE)
            .accesskit_node()
            .is_disabled()
    );
    // A rule that is judged can be changed.
    retype_balance(&mut screen, "8");
    let save = save_and_read(&mut screen);
    assert_eq!(compatible(&save).2, Some(8));

    let key_limit = reading(vec![window("key_limit", "$3.80 remaining")]);
    let mut screen = opened(view_with(None, Some(5)), vec![key_limit]);
    capture_themed(&mut screen, "openrouter-form-key-limit-reading");
    capture_at_balance_rule(&mut screen, "openrouter-form-key-limit-rule");
    screen.get_by_label("Key limit remaining");
    screen.get_by_label("$3");
    screen.get_by_label("limit_remaining of this API key \u{2014} not the account balance");
    screen.get_by_label("Judged on: key limit remaining");

    let nothing = reading(Vec::new());
    let mut screen = opened(view_with(None, None), vec![nothing]);
    capture_themed(&mut screen, "openrouter-form-no-balance-reading");
    capture_at_balance_rule(&mut screen, "openrouter-form-no-balance-rule");
    screen.get_by_label("Balance");
    screen.get_by_label("\u{2013}");
    assert!(
        screen
            .get_by_role_and_label(Role::TextInput, BALANCE)
            .accesskit_node()
            .is_disabled()
    );
    screen.get_by_label_contains("no account balance or key limit is available");
}

// Given: a saved balance rule of $5 and a reading that names no balance (nothing read, or a
//        reading that failed after it had named $12.40)
// When: the form is opened and saved without touching the rule
// Then: the field is off and shows nothing, whatever the reading last held, and the save sends the
//       rule as it was
#[test]
fn a_rule_that_cannot_be_judged_is_read_only_and_saved_as_it_was() {
    let failed = |state| {
        let mut quota = reading(vec![window("balance", "$12.40 remaining")]);
        quota.state = state;
        quota
    };
    for quotas in [
        vec![reading(Vec::new())],
        vec![failed(QuotaState::Stale)],
        vec![failed(QuotaState::Unavailable)],
    ] {
        let mut screen = opened(view_with(None, Some(5)), quotas);
        assert!(
            screen
                .get_by_role_and_label(Role::TextInput, BALANCE)
                .accesskit_node()
                .is_disabled(),
            "a rule nothing is judged on cannot be changed"
        );
        screen.get_by_label_contains("no account balance or key limit is available");
        assert!(
            screen
                .query_all_by_label("Judged on: account balance")
                .next()
                .is_none()
        );
        edit_provider(&mut screen);
        let save = save_and_read(&mut screen);
        assert_eq!(compatible(&save).2, Some(5));
    }
}

// Given: an OpenRouter form
// When: its quota used rule is looked at
// Then: the field is off and says OpenRouter reports a balance, not a quota used
#[test]
fn openrouter_takes_no_quota_used_rule() {
    let screen = opened(view_with(None, None), Vec::new());
    screen
        .get_by_role_and_label(Role::TextInput, "Stop new runs at quota used")
        .scroll_to_me();
    assert!(
        screen
            .get_by_role_and_label(Role::TextInput, "Stop new runs at quota used")
            .accesskit_node()
            .is_disabled()
    );
    screen.get_by_label_contains("OpenRouter reports a balance");
}

/// The API key field: the first of the two key fields of a new OpenRouter form.
fn first_key<'a>(screen: &'a Harness<'static, Screen>) -> egui_kittest::Node<'a> {
    let keys: Vec<_> = screen.query_all_by_role(Role::PasswordInput).collect();
    assert_eq!(keys.len(), 2, "the API key and the Management key");
    keys.into_iter().next().unwrap()
}

/// What the footer would hold for the provider `or` after the reading changed to `quotas`.
fn reading_changes(screen: &mut Harness<'static, Screen>, quotas: &[ProviderQuota]) {
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
        .set_quota_profiles(quotas);
    screen.run_steps(6);
}

// Given: a saved balance rule of $5, a balance that is read, and the rule edited to $8
// When: the reading fails (Stale) so the field goes off, and the form is saved
// Then: the save sends the rule the provider has ($5), not the $8 that is hidden; saved while the
//       balance is still read, it sends the $8; a form that saves a new provider sends none
#[test]
fn a_field_that_went_off_sends_the_saved_rule_not_the_hidden_edit() {
    let ready = reading(vec![window("balance", "$12.40 remaining")]);
    let mut stale = ready.clone();
    stale.state = QuotaState::Stale;

    let mut screen = opened(view_with(None, Some(5)), vec![ready.clone()]);
    retype_balance(&mut screen, "8");
    reading_changes(&mut screen, std::slice::from_ref(&stale));
    assert!(
        screen
            .get_by_role_and_label(Role::TextInput, BALANCE)
            .accesskit_node()
            .is_disabled()
    );
    let save = save_and_read(&mut screen);
    assert_eq!(compatible(&save).2, Some(5));

    let mut screen = opened(view_with(None, Some(5)), vec![ready.clone()]);
    retype_balance(&mut screen, "8");
    let save = save_and_read(&mut screen);
    assert_eq!(compatible(&save).2, Some(8));

    // The edit is still there when the balance is read again.
    let mut screen = opened(view_with(None, Some(5)), vec![ready.clone()]);
    retype_balance(&mut screen, "8");
    reading_changes(&mut screen, std::slice::from_ref(&stale));
    reading_changes(&mut screen, &[ready]);
    let save = save_and_read(&mut screen);
    assert_eq!(compatible(&save).2, Some(8));

    // No rule is saved yet: a field that is off sends none.
    let mut screen = new_form_with_api_key();
    let save = save_and_read(&mut screen);
    assert_eq!(compatible(&save).2, None);
}
