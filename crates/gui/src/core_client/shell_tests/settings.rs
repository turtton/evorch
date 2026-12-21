//! The settings modal in the full window: each ⚙ entry opens the modal on its tab over the
//! core's snapshot, sign-in lives in the Providers section, and the text reads in English.
use super::*;
use egui_kittest::kittest::NodeT;
use workbench_protocol::namespaces::{
    auth::{AuthQuery, AuthReply, AuthStatus, CredentialSlot, CredentialState, LoginMethod},
    settings::{
        CredentialRef, ModelKind, ModelView, ProviderKind, ProviderTemplate, ProviderView,
        SettingsCommand, SettingsQuery, SettingsReply, SettingsRevision, SettingsSnapshot,
    },
};

const DOCUMENT: &str = r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:11434/v1"
api_key_env = "LOCAL_KEY"
models = ["qwen3-coder", "gpt-oss-20b"]
default_model = "qwen3-coder"

[providers.codex]
type = "openai-codex"
api_protocol = "openai-codex-responses"
base_url = "https://chatgpt.com/backend-api/codex"
credential = { type = "keyring", service = "evorch", account = "codex" }
models = ["gpt-5.2", "gpt-5.3-codex"]
default_model = "gpt-5.3-codex"

[providers.claude]
type = "anthropic-subscription"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-sonnet-5-5"]
default_model = "claude-sonnet-5-5"

[routing.routes]
worker = [{ profile = "claude", model = "claude-sonnet-5-5" }, { profile = "codex" }]
fast = [{ profile = "local", model = "qwen3-coder" }]

[agents.explorer]
models = [{ route = "fast" }]
"#;

fn provider(
    name: &str,
    kind: ProviderKind,
    models: &[&str],
    credential: CredentialRef,
) -> ProviderView {
    let quota = matches!(
        kind,
        ProviderKind::OpenaiCodex
            | ProviderKind::AnthropicSubscription
            | ProviderKind::Cursor
            | ProviderKind::KimiSubscription
    );
    ProviderView {
        name: name.into(),
        kind,
        base_url: String::new(),
        credential,
        models: models
            .iter()
            .map(|id| ModelView {
                id: (*id).into(),
                enabled: true,
                kind: ModelKind::Chat,
                context_override: None,
            })
            .collect(),
        excluded_models: vec![],
        default_model: models[0].into(),
        show_quota: quota,
        quota_supported: quota,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
    }
}

fn keyring(account: &str) -> CredentialRef {
    CredentialRef::Keyring {
        service: "evorch".into(),
        account: account.into(),
    }
}

fn snapshot() -> SettingsSnapshot {
    let revision = SettingsRevision::new("a".repeat(64)).unwrap();
    SettingsSnapshot {
        include_notices: Vec::new(),
        resident_sessions: None,
        revision: revision.clone(),
        applied_revision: Some(revision),
        apply_failure: None,
        document: DOCUMENT.into(),
        providers: vec![
            ProviderView {
                base_url: "http://localhost:11434/v1".into(),
                ..provider(
                    "local",
                    ProviderKind::OpenaiCompatible,
                    &["qwen3-coder", "gpt-oss-20b"],
                    CredentialRef::Env {
                        var: "LOCAL_KEY".into(),
                    },
                )
            },
            provider(
                "codex",
                ProviderKind::OpenaiCodex,
                &["gpt-5.3-codex", "gpt-5.2"],
                keyring("codex"),
            ),
            provider(
                "claude",
                ProviderKind::AnthropicSubscription,
                &["claude-sonnet-5-5"],
                keyring("claude"),
            ),
            provider(
                "api",
                ProviderKind::GithubCopilot,
                &["gpt-5"],
                CredentialRef::Env {
                    var: "OPENAI_API_KEY".into(),
                },
            ),
        ],
        problem: None,
        provider_templates: [
            (
                ProviderKind::Anthropic,
                "claude-api",
                "claude-sonnet-4-6",
                "ANTHROPIC_API_KEY",
            ),
            (
                ProviderKind::OpencodeGo,
                "opencode-go",
                "kimi-k3",
                "OPENCODE_API_KEY",
            ),
            (
                ProviderKind::Neuralwatt,
                "neuralwatt",
                "nw-small",
                "NEURALWATT_API_KEY",
            ),
        ]
        .into_iter()
        .map(|(kind, prefix, model, env)| ProviderTemplate {
            kind,
            name_prefix: prefix.into(),
            base_url: format!("https://{prefix}.example.test/v1"),
            models: vec![model.into()],
            default_model: model.into(),
            credential_env: Some(env.into()),
        })
        // This fixture models a connected Core that offers subscription login,
        // independently of the desktop's operating system.
        .chain([ProviderTemplate {
            kind: ProviderKind::AnthropicSubscription,
            name_prefix: "claude".into(),
            base_url: "https://api.anthropic.com".into(),
            models: vec!["claude-sonnet-5-5".into()],
            default_model: "claude-sonnet-5-5".into(),
            credential_env: None,
        }])
        .collect(),
    }
}

fn is_japanese(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}')
}

fn japanese_texts(screen: &Screen) -> std::collections::BTreeSet<String> {
    screen
        .harness
        .query_all_by(|node| {
            [node.label(), node.value()]
                .into_iter()
                .flatten()
                .any(|text| text.chars().any(is_japanese))
        })
        .map(|node| {
            let node = node.accesskit_node();
            format!("{:?} {:?}", node.label(), node.value())
        })
        .collect()
}

fn assert_english(screen: &Screen, before: &std::collections::BTreeSet<String>) {
    let added: Vec<_> = japanese_texts(screen).difference(before).cloned().collect();
    assert!(added.is_empty(), "{added:?}");
}

fn open(
    screen: &mut Screen,
    entry: &str,
    answer: impl Fn(&FeatureAction) -> Option<FeatureReply>,
) -> std::collections::BTreeSet<String> {
    // The composer may have requested the shared feature view before the menu opens.
    let initial = screen.settle();
    let before = japanese_texts(screen);
    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(2);
    match screen.harness.query_by_label(entry) {
        Some(item) => item.click(),
        None => screen.harness.get_by_label_contains(entry).click(),
    }
    screen.harness.run_steps(2);
    let replies: Vec<_> = initial
        .into_iter()
        .chain(screen.settle())
        .filter_map(|action| match action {
            Action::Feature(action) => {
                answer(&action).map(|reply| (action.feature, action.tag, reply))
            }
            _ => None,
        })
        .collect();
    assert!(!replies.is_empty(), "{entry} asked nothing");
    {
        let mut shared = screen.shared.lock().unwrap();
        for (feature, tag, reply) in replies {
            shared.features.reply(feature, tag, reply);
        }
    }
    // The modal sizes itself over its first frames before it takes clicks.
    screen.harness.run_steps(8);
    before
}

/// The role profile the core shows for the file above: two routes, the explorer bound to one.
fn binding_settings(action: &FeatureAction) -> Option<FeatureReply> {
    use crate::model::view_fixture::{candidate, provider as view_provider, role, route, view};
    use workbench_protocol::namespaces::settings::ProviderKind;
    matches!(
        action.request,
        FeatureRequest::Query(Query::Settings(SettingsQuery::GetBindingSettings { .. }))
    )
    .then(|| {
        let local = view_provider(
            "local",
            ProviderKind::OpenaiCompatible,
            "qwen3-coder",
            &[("qwen3-coder", ModelKind::Chat)],
            false,
        );
        let mut fast = route(
            "fast",
            vec![candidate("local", Some("qwen3-coder"), ModelKind::Chat)],
        );
        fast.explicit_users = vec!["explorer".into()];
        let worker = route("worker", vec![candidate("local", None, ModelKind::Chat)]);
        let mut view = view(
            vec![local],
            vec![worker, fast],
            vec![role("explorer", &["fast"])],
        );
        view.revision = SettingsRevision::new("a".repeat(64)).unwrap();
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(view),
        ))))
    })
}

fn settings_snapshot(action: &FeatureAction) -> Option<FeatureReply> {
    matches!(
        action.request,
        FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
    )
    .then(|| {
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
            snapshot(),
        )))))
    })
}

/// ⚙ → Model Settings, then the section `section` of its navigation.
fn settings(section: &str) -> (Screen, std::collections::BTreeSet<String>) {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let before = open(&mut screen, "Model Settings", |action| {
        settings_snapshot(action).or_else(|| auth_status(action))
    });
    if section != "Providers" {
        screen.harness.get_by_label(section).click();
        screen.harness.run_steps(8);
        let replies: Vec<_> = screen
            .settle()
            .into_iter()
            .filter_map(|action| match action {
                Action::Feature(action) => {
                    binding_settings(&action).map(|reply| (action.feature, action.tag, reply))
                }
                _ => None,
            })
            .collect();
        assert!(!replies.is_empty(), "{section} asked for no view");
        {
            let mut shared = screen.shared.lock().unwrap();
            for (feature, tag, reply) in replies {
                shared.features.reply(feature, tag, reply);
            }
        }
        screen.harness.run_steps(8);
    }
    (screen, before)
}

// Given: a core whose file has four providers of four types
// When: ⚙ → Model Settings
// Then: the list names each provider, the first is open with its Account card, connection and
//       models, the Add menu offers each kind, and Delete asks before anything is sent
#[test]
fn the_providers_section_lists_providers_and_confirms_a_delete() {
    let (mut screen, before) = settings("Providers");
    let harness = &screen.harness;
    harness.get_by_label("Sign-in and models");
    for name in ["local", "codex", "claude", "api"] {
        harness.get_by_role_and_label(egui::accesskit::Role::Button, name);
    }
    for label in [
        "OpenAI-compatible",
        "Add",
        "Refresh credentials",
        "Duplicate provider",
        "Delete provider",
        "Name",
        "Base URL",
        "Save",
        "Discard",
        "qwen3-coder",
        "gpt-oss-20b",
    ] {
        harness.get_by_label(label);
    }
    assert_english(&screen, &before);
    screen.capture("providers");

    screen.harness.get_by_label("Add").click();
    screen.harness.run_steps(4);
    for kind in [
        "Codex",
        "Claude",
        "Claude API",
        "Cursor",
        "Kimi",
        "OpenCode Go",
        "Neuralwatt",
    ] {
        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, kind);
    }
    screen.capture("add-menu");
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(4);

    screen.harness.get_by_label("Delete provider").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Delete local?");
    screen.harness.get_by_label("Delete");
    screen.harness.get_by_label("Cancel");
    screen
        .harness
        .get_by_label("Sign-in / API key is kept.")
        .hover();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(
        "The provider is removed from the settings. Its stored sign-in or API key is not deleted: sign out first to remove it.",
    );
    assert!(
        screen.settle().is_empty(),
        "nothing is sent before the confirmation"
    );
    screen.capture("delete-confirm");
    screen.harness.get_by_label("Cancel").click();
    screen.harness.run_steps(4);
    assert!(screen.harness.query_by_label("Delete local?").is_none());
    assert_english(&screen, &before);
}

// Given: sign-ins that expire later or expired, a key that is missing, and a provider of a
//        type the form cannot write
// When: each provider is chosen in Model Settings → Providers
// Then: its Account card shows its state with a readable expiry, the way to sign in or out,
//       and the unsupported type is read-only with a way to the Config file, in English
#[test]
fn the_account_card_reads_state_and_expiry_in_english() {
    let (mut screen, before) = settings("Providers");
    let select = |screen: &mut Screen, name: &str| {
        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, name)
            .click();
        screen.harness.run_steps(8);
    };
    screen
        .harness
        .get_by_label("Environment variable LOCAL_KEY is not set");
    screen.harness.get_by_label("$LOCAL_KEY");
    screen.capture("provider-api-key-missing");

    select(&mut screen, "codex");
    let harness = &screen.harness;
    harness.get_by_label_contains("Signed in · token expires in 5h");
    harness.get_by_label("Continue with ChatGPT");
    harness.get_by_label("Sign out");
    harness.get_by_label("Codex subscription");
    assert_english(&screen, &before);
    screen.capture("provider-signed-in");

    select(&mut screen, "claude");
    let harness = &screen.harness;
    harness.get_by_label("Signed in · token expired");
    harness.get_by_label("Token expired; it will renew automatically when used.");
    assert_english(&screen, &before);

    select(&mut screen, "api");
    let harness = &screen.harness;
    harness.get_by_label("Open Config file");
    harness.get_by_label("GitHub Copilot");
    assert!(
        harness.query_by_label("Save").is_none(),
        "a type the form cannot write has nothing to save"
    );
    assert_english(&screen, &before);
    screen.capture("provider-config-file-only");
}

// Given: a file with two routes / When: ⚙ → Model Settings → Routing
// Then: the legacy routing editor shows the routes of the file
#[test]
fn the_routing_tab_shows_the_routes_of_the_file() {
    let (mut screen, before) = settings("Routing");
    let harness = &screen.harness;
    harness.get_by_label(
        "Logical model name to real provider and model. Candidates are tried from the top",
    );
    harness.get_by_label("Save routing");
    assert_english(&screen, &before);
    screen.capture("routing");
}

// Given: a file bound to routes `worker` and `fast` / When: each gets a candidate added
// Then: the footer counts the two unsaved routes beside one Save and one Discard
#[test]
fn two_edited_routes_show_one_count_and_one_save() {
    let (mut screen, before) = settings("Routing");
    for route in ["worker", "fast"] {
        screen
            .harness
            .get_by_label(&format!("Route {route}"))
            .click();
        screen.harness.run_steps(3);
        screen.harness.get_by_label("Add candidate").click();
        screen.harness.run_steps(3);
    }
    let harness = &screen.harness;
    harness.get_by_label("● 2 routes unsaved");
    assert!(
        !harness
            .get_by_label("Save routing")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        !harness
            .get_by_label("Discard")
            .accesskit_node()
            .is_disabled()
    );
    assert_english(&screen, &before);
    screen.capture("routing-unsaved");
}

// Given: a file binding the explorer to a route / When: ⚙ → Model Settings → Agent Roles
// Then: the legacy role editor is shown with its Save
#[test]
fn the_agent_roles_tab_shows_the_roles_of_the_file() {
    let (mut screen, before) = settings("Agent Roles");
    screen
        .harness
        .get_by_label("Which route each agent role uses, and how it is tuned");
    assert_english(&screen, &before);
    screen.capture("roles");
}

fn auth_status(action: &FeatureAction) -> Option<FeatureReply> {
    let FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {})) = action.request
    else {
        return None;
    };
    let now = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let slot = |profile: &str, kind, storage, state, login| CredentialSlot {
        sdk: None,
        profile: profile.into(),
        kind,
        storage,
        state,
        login,
        fingerprint: None,
    };
    Some(FeatureReply::Query(Ok(QueryReply::Auth(
        AuthReply::Status(AuthStatus {
            revision: Revision(1),
            slots: vec![
                slot(
                    "codex",
                    ProviderKind::OpenaiCodex,
                    keyring("codex"),
                    CredentialState::Present {
                        expires_at_unix: Some(now + 5 * 3600 + 1800),
                    },
                    Some(LoginMethod::Codex),
                ),
                slot(
                    "claude",
                    ProviderKind::AnthropicSubscription,
                    keyring("claude"),
                    CredentialState::Present {
                        expires_at_unix: Some(now.saturating_sub(600)),
                    },
                    Some(LoginMethod::Claude),
                ),
                slot(
                    "kimi",
                    ProviderKind::KimiSubscription,
                    keyring("kimi"),
                    CredentialState::Present {
                        expires_at_unix: None,
                    },
                    None,
                ),
                slot(
                    "local",
                    ProviderKind::OpenaiCompatible,
                    CredentialRef::Env {
                        var: "LOCAL_KEY".into(),
                    },
                    CredentialState::Missing,
                    None,
                ),
                slot(
                    "cursor",
                    ProviderKind::Cursor,
                    keyring("cursor"),
                    CredentialState::Missing,
                    Some(LoginMethod::Cursor),
                ),
            ],
        }),
    ))))
}

// Given: the smallest supported window, 960×600
// When: Model Settings is opened on each of its sections
// Then: the × and the navigation are inside the window, and the modal's body scrolls rather
//       than pushing anything out of it
#[test]
fn model_settings_keeps_its_controls_in_a_minimum_window() {
    let size = egui::vec2(960.0, 600.0);
    let screen_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
    for section in ["Providers", "Routing", "Agent Roles"] {
        let mut screen = screen(size);
        let _ = open(&mut screen, "Model Settings", settings_snapshot);
        if section != "Providers" {
            screen.harness.get_by_label(section).click();
        }
        screen.harness.run_steps(8);
        for label in ["Close", "Providers", "Routing", "Agent Roles"] {
            let nodes: Vec<_> = screen.harness.get_all_by_label(label).collect();
            assert!(!nodes.is_empty(), "{label} on {section}");
            for node in nodes {
                let rect = node.rect();
                assert!(
                    screen_rect.contains_rect(rect),
                    "{label} on {section}: {rect:?} outside {screen_rect:?}"
                );
            }
        }
        if section == "Providers" {
            screen.capture("minimum");
        }
    }
}

/// Presses Fetch models of the open provider `provider`, finishes the operation, and answers the
/// read of its result with `models`.
fn fetch_models_of(screen: &mut Screen, provider: &str, models: &[&str]) {
    use workbench_protocol::{
        commands::{CommandReply, CommandResult},
        events::UiEvent,
        namespaces::settings::{
            ProviderModelCandidates, SettingsCommand, SettingsEvent, SettingsOperationKind,
            SettingsOperationView, SettingsResult,
        },
        operation::{OperationState, OperationView},
        wire::Revision,
    };
    // A Codex provider's ACCOUNT card asked for the account's models when it opened; that
    // earlier read is not the one the panel starts.
    let _ = screen.settle();
    screen.harness.get_by_label("Fetch models").click();
    let sent = screen.settle();
    let (tag, operation_id) = sent
        .iter()
        .find_map(|action| match action {
            Action::Feature(FeatureAction {
                tag,
                request:
                    FeatureRequest::Command(workbench_protocol::commands::Command::Settings(
                        SettingsCommand::FetchProviderModels(fetch),
                    )),
                ..
            }) => {
                assert_eq!(fetch.provider, provider);
                Some((*tag, fetch.operation_id.clone()))
            }
            _ => None,
        })
        .expect("Fetch models sent a fetch command");
    let view = |state| SettingsOperationView {
        operation: OperationView {
            operation_id: operation_id.clone(),
            state,
            revision: Revision(1),
            result: None,
        },
        kind: SettingsOperationKind::FetchProviderModels,
        revision: None,
        message: None,
    };
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.features.reply(
            FeatureId::Settings,
            tag,
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Settings(
                SettingsResult::Operation(view(OperationState::Pending)),
            )))),
        );
        shared.features.event(&UiEvent::Settings(
            SettingsEvent::SettingsOperationCompleted {
                operation: view(OperationState::Ready),
            },
        ));
    }
    let read = screen.settle();
    let tag = read
        .iter()
        .find_map(|action| match action {
            Action::Feature(FeatureAction {
                tag,
                request:
                    FeatureRequest::Query(Query::Settings(SettingsQuery::GetProviderModels { .. })),
                ..
            }) => Some(*tag),
            _ => None,
        })
        .expect("the finished fetch is read");
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Settings,
        tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProviderModels(
            ProviderModelCandidates {
                operation_id,
                provider: provider.into(),
                models: models.iter().map(|id| (*id).to_owned()).collect(),
                truncated: false,
                details: Vec::new(),
                account: None,
            },
        )))),
    );
    screen.harness.run_steps(8);
}

// Given: a signed-in Codex provider in Model Settings → Providers
// When: Fetch models is pressed and the core finishes the fetch
// Then: the panel lists what was found over the models table, models already added are marked,
//       the quota switch says what its default is, and the list marks quota-showing providers
#[test]
fn fetch_models_lists_what_the_core_found_and_the_quota_switch_names_its_default() {
    let (mut screen, before) = settings("Providers");
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "codex")
        .click();
    screen.harness.run_steps(8);
    fetch_models_of(
        &mut screen,
        "codex",
        &[
            "gpt-5.2",
            "gpt-5.3-codex",
            "gpt-5.4",
            "gpt-5.4-mini",
            "gpt-5.5",
        ],
    );
    for label in ["Fetched · 5 available", "Filter"] {
        screen.harness.get_by_label_contains(label);
    }
    for id in ["gpt-5.4", "gpt-5.4-mini", "gpt-5.5"] {
        screen.harness.get_by_label(id);
    }
    assert_english(&screen, &before);
    screen.capture("fetch-models");

    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::CheckBox,
            "Show quota in the status bar",
        )
        .scroll_to_me();
    screen.harness.run_steps(8);
    // The switch keeps its name and state; its default is no longer spelled out under it.
    let quota = screen.harness.get_by_role_and_label(
        egui::accesskit::Role::CheckBox,
        "Show quota in the status bar",
    );
    assert_eq!(
        quota.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    assert!(screen.harness.query_by_label("Default: on").is_none());
    screen.capture("quota-switch");
}

// Given: a provider of a type the form cannot write (read-only here)
// When: Fetch models is pressed and the core answers
// Then: the offered ids are listed, with no way to add them from here: the Config file is
//       where they go
#[test]
fn a_read_only_provider_can_fetch_models_and_only_lists_them() {
    let (mut screen, before) = settings("Providers");
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "api")
        .click();
    screen.harness.run_steps(8);
    screen.harness.get_by_label("Open Config file");
    fetch_models_of(&mut screen, "api", &["claude-x", "claude-y"]);
    for id in ["claude-x", "claude-y"] {
        screen.harness.get_by_label(id);
    }
    screen
        .harness
        .get_by_label_contains("add the model IDs there");
    assert!(
        screen
            .harness
            .query_by_label_contains("Add selected")
            .is_none(),
        "nothing is added to a form that does not exist"
    );
    assert_english(&screen, &before);
    screen.capture("fetch-models-read-only");
}

/// What the host would read back for a saved API-key gateway, under whatever name it was saved.
fn view_of_saved(input: &workbench_protocol::namespaces::settings::ProviderInput) -> ProviderView {
    use workbench_protocol::namespaces::settings::{OpenaiCompatibleKind, ProviderInput};
    let ProviderInput::OpenaiCompatible {
        name,
        kind,
        base_url,
        credential,
        models,
        excluded_models,
        default_model,
        stop_at_quota_used_percent,
        stop_below_balance_usd,
        show_quota,
        max_concurrent_requests,
        management_credential,
    } = input
    else {
        panic!("a gateway is saved as an API-key provider");
    };
    ProviderView {
        name: name.clone(),
        kind: match kind {
            OpenaiCompatibleKind::OpencodeGo => ProviderKind::OpencodeGo,
            OpenaiCompatibleKind::Neuralwatt => ProviderKind::Neuralwatt,
            other => panic!("not a hosted gateway: {other:?}"),
        },
        base_url: base_url.clone(),
        credential: credential.clone(),
        models: models
            .iter()
            .map(|model| ModelView {
                id: model.id.clone(),
                enabled: model.enabled,
                kind: ModelKind::Chat,
                context_override: model.context_override,
            })
            .collect(),
        excluded_models: excluded_models.clone(),
        default_model: default_model.clone(),
        show_quota: show_quota.unwrap_or(true),
        quota_supported: true,
        max_concurrent_requests: *max_concurrent_requests,
        stop_at_quota_used_percent: *stop_at_quota_used_percent,
        stop_below_balance_usd: *stop_below_balance_usd,
        management_credential: management_credential.clone(),
    }
}

/// Model Settings → Providers over a snapshot that also holds `extra`.
fn settings_with(extra: ProviderView) -> (Screen, std::collections::BTreeSet<String>) {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let before = open(&mut screen, "Model Settings", |action| {
        matches!(
            action.request,
            FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
        )
        .then(|| {
            let mut with = snapshot();
            with.providers.push(extra.clone());
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
                with,
            )))))
        })
        .or_else(|| auth_status(action))
    });
    (screen, before)
}

// Given: OpenCode Go or Neuralwatt added from the Add menu and saved under an alias
// When: the saved provider is read back, edited again, asked for its models and offered in the
//       model picker
// Then: every step keeps the dedicated kind, its environment credential, its default model and
//       its quota switch, whatever the profile is called
#[test]
fn a_hosted_gateway_under_an_alias_keeps_its_kind_from_add_to_the_picker() {
    use egui::{Key, Modifiers, accesskit::Role};
    use workbench_protocol::{
        commands::Command,
        namespaces::settings::{CredentialRef, ProviderInput, SettingsCommand},
    };

    for (entry, kind, key, model, label) in [
        (
            "OpenCode Go",
            ProviderKind::OpencodeGo,
            "OPENCODE_API_KEY",
            "kimi-k3",
            "opencode-go",
        ),
        (
            "Neuralwatt",
            ProviderKind::Neuralwatt,
            "NEURALWATT_API_KEY",
            "nw-small",
            "neuralwatt",
        ),
    ] {
        let alias = "team-gateway";
        // Add → save under the alias, with the quota switch off.
        let (mut screen, _) = settings("Providers");
        screen.harness.get_by_label("Add").click();
        screen.harness.run_steps(4);
        screen
            .harness
            .get_by_role_and_label(Role::Button, entry)
            .click();
        screen.harness.run_steps(8);
        screen
            .harness
            .get_by_role_and_label(Role::Button, "Env var")
            .click();
        screen.harness.run_steps(4);
        let name = screen
            .harness
            .get_by_role_and_label(Role::TextInput, "Name");
        name.focus();
        screen.harness.run_steps(2);
        screen
            .harness
            .key_press_modifiers(Modifiers::COMMAND, Key::A);
        screen.harness.run_steps(2);
        screen
            .harness
            .get_by_role_and_label(Role::TextInput, "Name")
            .type_text(alias);
        screen.harness.run_steps(4);
        screen
            .harness
            .get_by_role_and_label(Role::CheckBox, "Show quota in the status bar")
            .scroll_to_me();
        screen.harness.run_steps(4);
        screen
            .harness
            .get_by_role_and_label(Role::CheckBox, "Show quota in the status bar")
            .click();
        screen.harness.run_steps(4);
        screen.harness.get_by_label("Save").scroll_to_me();
        screen.harness.run_steps(4);
        screen.harness.get_by_label("Save").click();
        let saved =
            screen
                .settle()
                .into_iter()
                .find_map(|action| match action {
                    Action::Feature(FeatureAction {
                        request:
                            FeatureRequest::Command(Command::Settings(SettingsCommand::SaveProvider(
                                save,
                            ))),
                        ..
                    }) => Some(save.provider),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{entry}: Save sent a provider"));
        let ProviderInput::OpenaiCompatible {
            name: saved_name,
            credential,
            default_model,
            show_quota,
            kind: saved_kind,
            ..
        } = &saved
        else {
            panic!("{entry}: an API-key provider was expected");
        };
        assert_eq!(saved_name, alias, "{entry}");
        assert_eq!(default_model, model, "{entry}");
        assert_eq!(*show_quota, Some(false), "{entry}");
        assert_eq!(
            credential,
            &CredentialRef::Env { var: key.into() },
            "{entry}"
        );
        assert_eq!(format!("{saved_kind:?}"), format!("{kind:?}"), "{entry}");

        // Read back → edit again → fetch models → add one → save again.
        let (mut screen, before) = settings_with(view_of_saved(&saved));
        screen
            .harness
            .get_by_role_and_label(Role::Button, alias)
            .click();
        screen.harness.run_steps(8);
        screen.harness.get_by_label_contains(entry);
        assert!(
            screen.harness.query_all_by_value(key).next().is_some(),
            "{entry}: {key} in the form"
        );
        let quota = screen
            .harness
            .get_by_role_and_label(Role::CheckBox, "Show quota in the status bar");
        quota.scroll_to_me();
        screen.harness.run_steps(4);
        assert_eq!(
            screen
                .harness
                .get_by_role_and_label(Role::CheckBox, "Show quota in the status bar")
                .accesskit_node()
                .toggled(),
            Some(egui::accesskit::Toggled::False),
            "{entry}: the quota switch is still off"
        );
        fetch_models_of(&mut screen, alias, &[model, "listed-by-the-gateway"]);
        screen.harness.get_by_label("listed-by-the-gateway").click();
        screen.harness.run_steps(2);
        screen
            .harness
            .get_by_label("Add selected (1)")
            .scroll_to_me();
        screen.harness.run_steps(4);
        screen.harness.get_by_label("Add selected (1)").click();
        screen.harness.run_steps(4);
        screen.harness.get_by_label("Save").scroll_to_me();
        screen.harness.run_steps(4);
        screen.harness.get_by_label("Save").click();
        assert_english(&screen, &before);
        let resaved =
            screen
                .settle()
                .into_iter()
                .find_map(|action| match action {
                    Action::Feature(FeatureAction {
                        request:
                            FeatureRequest::Command(Command::Settings(SettingsCommand::SaveProvider(
                                save,
                            ))),
                        ..
                    }) => Some(save),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{entry}: the second Save sent a provider"));
        assert_eq!(resaved.original_name.as_deref(), Some(alias), "{entry}");
        let ProviderInput::OpenaiCompatible {
            name: resaved_name,
            kind: resaved_kind,
            credential: resaved_credential,
            models,
            default_model: resaved_default,
            show_quota: resaved_quota,
            ..
        } = &resaved.provider
        else {
            panic!("{entry}: an API-key provider was expected");
        };
        assert_eq!(resaved_name, alias, "{entry}");
        assert_eq!(format!("{resaved_kind:?}"), format!("{kind:?}"), "{entry}");
        assert_eq!(resaved_credential, credential, "{entry}");
        assert_eq!(resaved_default, model, "{entry}");
        assert_eq!(*resaved_quota, Some(false), "{entry}");
        let kept: Vec<_> = models.iter().map(|m| (m.id.as_str(), m.enabled)).collect();
        assert_eq!(
            kept,
            [(model, true), ("listed-by-the-gateway", true)],
            "{entry}"
        );

        // What the core would offer for the saved provider reaches the composer's picker,
        // which names the dedicated kind and lets the added model be chosen under the alias.
        let offered = workbench_protocol::namespaces::settings::ModelProfileChoice {
            name: resaved_name.clone(),
            provider_type: kind,
            models: models.iter().map(|m| m.id.clone()).collect(),
            default_model: Some(resaved_default.clone()),
            effort_levels: Default::default(),
            attributes: Default::default(),
        };
        let mut picker = screen_with_models(model, offered.clone());
        picker.harness.get_by_label(model).click();
        picker.harness.run_steps(2);
        // The row names the dedicated kind, not a generic compatible endpoint.
        let summaries = crate::panes::core_model_picker::profiles(
            &workbench_protocol::namespaces::settings::ProjectModelChoices {
                project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
                profiles: vec![offered.clone()],
                worker: workbench_protocol::namespaces::settings::RoleModelChoice {
                    model: model.into(),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                },
                orchestrator: workbench_protocol::namespaces::settings::RoleModelChoice {
                    model: model.into(),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                },
            },
            &Default::default(),
        );
        assert!(
            crate::model::model_picker::picker_rows(&summaries, label)
                .iter()
                .any(
                    |row| matches!(row, crate::model::model_picker::PickerRow::Model(option)
                    if option.provider == label && option.preference.profile == alias)
                ),
            "{entry}: the picker offers the alias as {label}"
        );
        // Automatic routing, the default model, then the model that was added.
        picker
            .harness
            .get_by_label_contains(&format!("{alias} / listed-by-the-gateway"));
        {
            picker.harness.key_press(Key::ArrowDown);
            picker.harness.run_steps(2);
        }
        {
            picker.harness.key_press(Key::ArrowDown);
            picker.harness.run_steps(2);
        }
        // The model has no listed effort levels, so the picker offers the common ones; the
        // first row keeps the provider default.
        for _ in 0..2 {
            picker.harness.key_press(Key::Enter);
            picker.harness.run_steps(2);
        }
        picker.harness.run_steps(2);
        let mut sent = Vec::new();
        while let Ok(action) = picker.actions.try_recv() {
            sent.push(action);
        }
        let chosen = sent
            .into_iter()
            .find_map(|action| match action {
                Action::Feature(FeatureAction {
                    request:
                        FeatureRequest::Command(Command::Workspace(
                            workbench_protocol::namespaces::workspace::WorkspaceCommand::SetThreadModelChoice(
                                save,
                            ),
                        )),
                    ..
                }) => Some(save),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{entry}: the choice reached the core"));
        let workbench_protocol::commands::ModelChoice::Explicit(chosen) = &chosen.choice else {
            panic!("{entry}: an explicit choice");
        };
        assert_eq!(
            (chosen.profile.as_str(), chosen.model.as_deref()),
            (alias, Some("listed-by-the-gateway")),
            "{entry}"
        );
        assert_eq!(chosen.reasoning_effort, None, "{entry}");
    }
}

/// A window whose core offers `profile` to the composer, with `default` as the role's model.
fn screen_with_models(
    default: &str,
    profile: workbench_protocol::namespaces::settings::ModelProfileChoice,
) -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    MODEL_FIXTURE.with_borrow_mut(|fixture| *fixture = (default.into(), vec![profile]));
    screen.settle();
    screen.harness.run_steps(2);
    screen
}

fn idle_view(enabled: bool) -> workbench_protocol::namespaces::settings::FeatureSettingsView {
    idle_view_with(enabled, true)
}

fn idle_view_with(
    enabled: bool,
    compaction_enabled: bool,
) -> workbench_protocol::namespaces::settings::FeatureSettingsView {
    use workbench_protocol::namespaces::settings::{
        FeatureSection, IdleCompactionFeature, IdleDelayChoice, IdleModelDelay, IdleProfileDefault,
        IdleProviderDelay,
    };
    let mut saved = super::features::values(false);
    saved.idle_compaction = IdleCompactionFeature {
        enabled,
        threshold_percent: 40,
        compaction_enabled,
        providers: vec![IdleProviderDelay {
            profile: "claude".into(),
            delay: IdleDelayChoice::Inherit,
            models: vec![IdleModelDelay {
                model: "claude-sonnet-5-5".into(),
                delay: IdleDelayChoice::Minutes(30),
            }],
        }],
    };
    let mut view = super::features::view('a', saved, &[] as &[FeatureSection]);
    view.idle_defaults = [
        ("local", None),
        ("codex", None),
        ("claude", Some(55)),
        ("api", Some(4)),
    ]
    .into_iter()
    .map(|(profile, default_minutes)| IdleProfileDefault {
        profile: profile.into(),
        default_minutes,
    })
    .collect();
    view
}

fn feature_view(action: &FeatureAction, enabled: bool) -> Option<FeatureReply> {
    matches!(
        action.request,
        FeatureRequest::Query(Query::Settings(SettingsQuery::GetFeatureSettings {}))
    )
    .then(|| {
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::FeatureSettings(
            Box::new(idle_view(enabled)),
        ))))
    })
}

fn open_model_settings_with_idle(enabled: bool) -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    open(&mut screen, "Model Settings", |action| {
        settings_snapshot(action)
            .or_else(|| auth_status(action))
            .or_else(|| feature_view(action, enabled))
    });
    screen
}

fn open_model_settings_with_idle_and_compaction(enabled: bool, compaction_enabled: bool) -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    open(&mut screen, "Model Settings", |action| {
        settings_snapshot(action)
            .or_else(|| auth_status(action))
            .or_else(|| {
                matches!(
                    action.request,
                    FeatureRequest::Query(Query::Settings(SettingsQuery::GetFeatureSettings {}))
                )
                .then(|| {
                    FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::FeatureSettings(
                        Box::new(idle_view_with(enabled, compaction_enabled)),
                    ))))
                })
            })
    });
    screen
}

// Given: Model Settings while idle compaction is off in the saved settings
// When: it is opened
// Then: the navigation has the three sections and no Compaction
#[test]
fn model_settings_has_no_compaction_section_while_the_feature_is_off() {
    let screen = open_model_settings_with_idle(false);
    for name in ["Providers", "Routing", "Agent Roles"] {
        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, name);
    }
    assert!(
        screen
            .harness
            .query_by_role_and_label(egui::accesskit::Role::Button, "Compaction")
            .is_none()
    );
}

// Given: Model Settings while idle compaction is on, with a model override
// When: the Compaction section is opened and a provider is set to Off and saved
// Then: the table lists the providers with what each inherits and its Effective minutes, the
//       model row shows its override, and one save names only the row that changed
#[test]
fn the_compaction_section_edits_rows_and_saves_only_what_changed() {
    use workbench_protocol::namespaces::settings::{IdleDelayChange, IdleDelayChoice};
    let mut screen = open_model_settings_with_idle(true);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Compaction")
        .click();
    screen.harness.run_steps(8);
    screen.settle();
    let harness = &screen.harness;
    harness.get_by_label("Compact idle threads using at least");
    harness.get_by_label("Compact threads that wait for input before their prompt cache expires");
    // The defaults of the kinds, from the core: Claude subscription 55, Claude API 4, the
    // rest off.
    harness.get_by_label("55m");
    harness.get_by_label("4m");
    assert_eq!(harness.query_all_by_label("off").count(), 2);
    harness.get_by_label_contains("1 overridden");
    assert!(
        harness
            .query_all_by_label_contains("while waiting")
            .next()
            .is_none()
    );
    screen.capture("compaction-section");

    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::ComboBox, "api idle compaction")
        .click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Off").click();
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label_contains("Unsaved changes: 1 setting");
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Save compaction")
        .click();
    let sent: Vec<_> = screen
        .settle()
        .into_iter()
        .filter_map(|action| match action {
            Action::Feature(FeatureAction {
                request:
                    FeatureRequest::Command(workbench_protocol::commands::Command::Settings(
                        SettingsCommand::SaveFeatureSettings(save),
                    )),
                ..
            }) => Some(save),
            _ => None,
        })
        .collect();
    let [save] = sent.as_slice() else {
        panic!("one save was expected: {sent:?}");
    };
    assert_eq!(save.expected_revision.as_str(), "a".repeat(64));
    let idle = save.changes.idle_compaction.as_ref().unwrap();
    assert_eq!(idle.enabled, None);
    assert_eq!(idle.threshold_percent, None);
    assert_eq!(
        idle.delays,
        [IdleDelayChange {
            profile: "api".into(),
            model: None,
            delay: IdleDelayChoice::Off,
        }]
    );
    assert!(save.changes.pull_requests.is_none() && save.changes.browser.is_none());
}

// Given: Model Settings with idle compaction on and a Compaction edit not saved
// When: the modal is closed with "Discard and close" and opened again on the same revision
// Then: the section is made from the saved values again: the edit is gone, nothing is unsaved
//       and no save is sent
#[test]
fn discarding_and_closing_drops_the_compaction_edit_for_the_next_opening() {
    let mut screen = open_model_settings_with_idle(true);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Compaction")
        .click();
    screen.harness.run_steps(8);
    screen.settle();
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::ComboBox, "api idle compaction")
        .click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Off").click();
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label_contains("Unsaved changes: 1 setting");

    screen.harness.get_by_label("Close").click();
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label("Discard unsaved changes and close?");
    screen.harness.get_by_label("Discard and close").click();
    screen.harness.run_steps(4);
    screen.settle();

    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label_contains("Model Settings")
        .click();
    screen.harness.run_steps(8);
    let sent = screen.settle();
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Compaction")
        .click();
    screen.harness.run_steps(8);
    screen.settle();
    // The api row is back to inheriting its 4 minutes.
    screen.harness.get_by_label("4m");
    assert!(
        screen
            .harness
            .query_by_label_contains("Unsaved changes")
            .is_none()
    );
    let saves = sent
        .iter()
        .filter(|action| {
            matches!(
                action,
                Action::Feature(FeatureAction {
                    request: FeatureRequest::Command(
                        workbench_protocol::commands::Command::Settings(
                            SettingsCommand::SaveFeatureSettings(_)
                        )
                    ),
                    ..
                })
            )
        })
        .count();
    assert_eq!(saves, 0);
}

// Given: idle compaction on but compaction.enabled = false in the settings file
// When: the Compaction section is drawn
// Then: the choices keep what they inherit, and every Effective cell reads off
#[test]
fn nothing_is_effective_while_compaction_is_turned_off() {
    let mut screen = open_model_settings_with_idle_and_compaction(true, false);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Compaction")
        .click();
    screen.harness.run_steps(8);
    screen.settle();
    assert!(screen.harness.query_by_label("55m").is_none());
    assert!(screen.harness.query_by_label("4m").is_none());
    assert_eq!(screen.harness.query_all_by_label("off").count(), 4);
}

/// The `SaveProvider` among the actions `sent`, if any.
fn sent_save(
    sent: Vec<Action>,
) -> Option<Box<workbench_protocol::namespaces::settings::SaveProvider>> {
    use workbench_protocol::{commands::Command, namespaces::settings::SettingsCommand};
    sent.into_iter().find_map(|action| match action {
        Action::Feature(FeatureAction {
            request: FeatureRequest::Command(Command::Settings(SettingsCommand::SaveProvider(save))),
            ..
        }) => Some(save),
        _ => None,
    })
}

/// Types `text` over the whole text of the text input `label`.
fn retype(screen: &mut Screen, label: &str, text: &str) {
    use egui::{Key, Modifiers, accesskit::Role};
    screen
        .harness
        .get_by_role_and_label(Role::TextInput, label)
        .focus();
    screen.harness.run_steps(2);
    screen
        .harness
        .key_press_modifiers(Modifiers::COMMAND, Key::A);
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_role_and_label(Role::TextInput, label)
        .type_text(text);
    screen.harness.run_steps(4);
}

// Given: the Add menu, and a Claude API profile of the file under a name of its own
// When: Claude API is added and saved as prefilled, and the existing profile is opened and its
//       Base URL edited and saved
// Then: the menu keeps Claude API (an API key) apart from Claude (the subscription), both saves
//       are Anthropic API-key inputs naming only a credential reference, the edit quotes the
//       original name and revision, and the form has no sign-in and no quota switch
#[test]
fn claude_api_add_and_edit() {
    use egui::accesskit::Role;
    use workbench_protocol::namespaces::settings::{CredentialRef, ProviderInput};

    let (mut screen, _) = settings("Providers");
    screen.harness.get_by_label("Add").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_role_and_label(Role::Button, "Claude");
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Claude API");
    screen.capture("claude-api-menu");
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Claude API")
        .click();
    screen.harness.run_steps(8);
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Env var")
        .click();
    screen.harness.run_steps(4);
    assert!(
        screen
            .harness
            .query_all_by_value("claude-api")
            .next()
            .is_some()
    );
    assert!(
        screen
            .harness
            .query_by_label("Show quota in the status bar")
            .is_none(),
        "the API has no quota to show"
    );
    assert!(screen.harness.query_by_label("Sign in to Claude").is_none());
    screen.harness.get_by_label("Save").scroll_to_me();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Save").click();
    let added = sent_save(screen.settle()).expect("Save sent a provider");
    assert_eq!(added.original_name, None);
    assert_eq!(added.expected_revision.as_str(), "a".repeat(64));
    assert_eq!(
        added.provider,
        ProviderInput::Anthropic {
            name: "claude-api".into(),
            base_url: "https://claude-api.example.test/v1".into(),
            credential: CredentialRef::Env {
                var: "ANTHROPIC_API_KEY".into()
            },
            models: vec![workbench_protocol::namespaces::settings::ModelInput {
                id: "claude-sonnet-4-6".into(),
                enabled: true,
                kind: None,
                context_override: None,
            }],
            excluded_models: vec![],
            default_model: "claude-sonnet-4-6".into(),
            max_concurrent_requests: None,
        }
    );

    let existing = ProviderView {
        base_url: "https://api.anthropic.com/v1".into(),
        ..provider(
            "claude-work",
            ProviderKind::Anthropic,
            &["claude-sonnet-4-6", "claude-opus-4-7"],
            CredentialRef::Env {
                var: "WORK_ANTHROPIC_KEY".into(),
            },
        )
    };
    let (mut screen, before) = settings_with(existing);
    screen
        .harness
        .get_by_role_and_label(Role::Button, "claude-work")
        .click();
    screen.harness.run_steps(8);
    screen.harness.get_by_label("Claude API");
    assert!(
        screen.harness.query_by_label("Open Config file").is_none(),
        "a Claude API profile is edited here"
    );
    assert!(screen.harness.query_by_label("Sign in to Claude").is_none());
    assert!(
        screen
            .harness
            .query_by_label("Show quota in the status bar")
            .is_none(),
        "the API has no quota to show"
    );
    assert!(
        screen
            .harness
            .query_all_by_value("WORK_ANTHROPIC_KEY")
            .next()
            .is_some()
    );
    retype(&mut screen, "Base URL", "https://proxy.example.test/v1");
    screen.capture("claude-api-edit");
    screen.harness.get_by_label("Save").scroll_to_me();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Save").click();
    assert_english(&screen, &before);
    let edited = sent_save(screen.settle()).expect("the edit Save sent a provider");
    assert_eq!(edited.original_name.as_deref(), Some("claude-work"));
    assert_eq!(edited.expected_revision.as_str(), "a".repeat(64));
    let ProviderInput::Anthropic {
        name,
        base_url,
        credential,
        models,
        default_model,
        ..
    } = edited.provider
    else {
        panic!("an Anthropic API-key provider was expected");
    };
    assert_eq!(name, "claude-work");
    assert_eq!(base_url, "https://proxy.example.test/v1");
    assert_eq!(
        credential,
        CredentialRef::Env {
            var: "WORK_ANTHROPIC_KEY".into()
        }
    );
    assert_eq!(default_model, "claude-sonnet-4-6");
    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["claude-sonnet-4-6", "claude-opus-4-7"]
    );
}

/// Opens the Claude API profile `claude-work` (capped at 3 requests), types `typed` over its Max
/// concurrent requests (`None` stops at the opened form, `Some("")` empties it) and presses Save. Returns the screen and the provider save the press sent, if any.
fn save_claude_work_with_cap(
    typed: Option<&str>,
) -> (
    Screen,
    Option<Box<workbench_protocol::namespaces::settings::SaveProvider>>,
) {
    use egui::{Key, accesskit::Role};
    let existing = ProviderView {
        base_url: "https://api.anthropic.com/v1".into(),
        max_concurrent_requests: Some(3),
        ..provider(
            "claude-work",
            ProviderKind::Anthropic,
            &["claude-sonnet-4-6"],
            CredentialRef::Env {
                var: "WORK_ANTHROPIC_KEY".into(),
            },
        )
    };
    let (mut screen, _) = settings_with(existing);
    screen
        .harness
        .get_by_role_and_label(Role::Button, "claude-work")
        .click();
    screen.harness.run_steps(8);
    match typed {
        None => return (screen, None),
        Some("") => {
            retype(&mut screen, "Max concurrent requests", "");
            screen.harness.key_press(Key::Backspace);
            screen.harness.run_steps(4);
        }
        Some(text) => retype(&mut screen, "Max concurrent requests", text),
    }
    screen
        .harness
        .get_by_label("Max concurrent requests")
        .scroll_to_me();
    screen.harness.run_steps(4);
    screen.capture(&format!("request-cap-typed-{}", typed.unwrap_or_default()));
    screen.harness.get_by_label("Save").scroll_to_me();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Save").click();
    let sent = sent_save(screen.settle());
    screen.harness.run_steps(6);
    (screen, sent)
}

// Given: the edit form of a Claude API profile that is capped at 3 requests
// When: it is opened, the cap is changed, and the field is emptied
// Then: the field shows 3 with its help text, the change is sent as the typed number, and an
//       empty field is sent as no cap (the core removes the key)
#[test]
fn the_request_cap_is_shown_changed_and_cleared_in_the_provider_form() {
    use workbench_protocol::namespaces::settings::ProviderInput;
    let cap = |sent: Option<Box<workbench_protocol::namespaces::settings::SaveProvider>>| match sent
        .expect("Save sent a provider")
        .provider
    {
        ProviderInput::Anthropic {
            max_concurrent_requests,
            ..
        } => max_concurrent_requests,
        other => panic!("an Anthropic API-key provider was expected: {other:?}"),
    };

    let (screen, sent) = save_claude_work_with_cap(None);
    screen.harness.get_by_label("Max concurrent requests");
    screen.harness.get_by_label("About max concurrent requests");
    assert!(
        screen
            .harness
            .query_by_label_contains("Leave empty for no limit")
            .is_none(),
        "the help is behind the \u{24d8}, not under the field"
    );
    assert!(
        screen.harness.query_all_by_value("3").next().is_some(),
        "the field starts from the saved cap"
    );
    assert!(sent.is_none(), "nothing is saved until the cap is edited");

    let (_, sent) = save_claude_work_with_cap(Some("12"));
    assert_eq!(cap(sent), Some(12));

    let (_, sent) = save_claude_work_with_cap(Some(""));
    assert_eq!(cap(sent), None);
}

// Given: the same form
// When: the cap is 0, negative, not a number, a fraction or too large for the core, and Save is pressed
// Then: nothing is sent and the form says why
#[test]
fn a_request_cap_that_is_not_a_positive_whole_number_is_refused_before_saving() {
    for typed in ["0", "-1", "abc", "2.5", "4 5", "99999999999"] {
        let (mut screen, sent) = save_claude_work_with_cap(Some(typed));
        screen.capture(&format!("request-cap-refused-{typed}"));
        assert!(sent.is_none(), "`{typed}` was sent");
        screen
            .harness
            .get_by_label_contains("a whole number from 1 to");
    }
}

fn sent_limit(
    sent: Vec<Action>,
) -> Option<workbench_protocol::namespaces::settings::SaveProviderRequestLimit> {
    use workbench_protocol::{commands::Command, namespaces::settings::SettingsCommand};
    sent.into_iter().find_map(|action| match action {
        Action::Feature(FeatureAction {
            request:
                FeatureRequest::Command(Command::Settings(SettingsCommand::SaveProviderRequestLimit(
                    save,
                ))),
            ..
        }) => Some(save),
        _ => None,
    })
}

/// Opens the read-only OpenAI API profile `openai-work` (capped at 3 requests), types `typed`
/// over its Max concurrent requests when given, presses Save limit, and returns the screen with
/// the limit command the press sent, if any. No form is opened: the rest stays read-only.
fn save_openai_limit(
    typed: Option<&str>,
) -> (
    Screen,
    Option<workbench_protocol::namespaces::settings::SaveProviderRequestLimit>,
) {
    use egui::{Key, accesskit::Role};
    let existing = ProviderView {
        base_url: "https://api.openai.com/v1".into(),
        max_concurrent_requests: Some(3),
        ..provider(
            "openai-work",
            ProviderKind::GithubCopilot,
            &["gpt-5"],
            CredentialRef::Env {
                var: "OPENAI_API_KEY".into(),
            },
        )
    };
    let (mut screen, _) = settings_with(existing);
    screen
        .harness
        .get_by_role_and_label(Role::Button, "openai-work")
        .click();
    screen.harness.run_steps(8);
    screen.harness.get_by_label("Open Config file");
    let Some(typed) = typed else {
        return (screen, None);
    };
    screen
        .harness
        .get_by_label("Max concurrent requests")
        .scroll_to_me();
    screen.harness.run_steps(4);
    retype(&mut screen, "Max concurrent requests", typed);
    if typed.is_empty() {
        screen.harness.key_press(Key::Backspace);
        screen.harness.run_steps(4);
    }
    screen.capture(&format!("openai-limit-typed-{typed}"));
    screen.harness.get_by_label("Save limit").click();
    let sent = sent_limit(screen.settle());
    screen.harness.run_steps(6);
    (screen, sent)
}

// Given: a read-only OpenAI API profile that is capped at 3 requests
// When: it is opened, the cap is changed and saved, and the field is emptied and saved
// Then: the field shows 3 beside the read-only detail, only the limit command is sent (quoting
//       the provider's name and the typed number), and an empty field is sent as no limit
#[test]
fn the_limit_of_a_read_only_provider_is_shown_changed_and_cleared() {
    let (mut screen, sent) = save_openai_limit(None);
    screen.harness.get_by_label("Max concurrent requests");
    screen.harness.get_by_label("About max concurrent requests");
    assert!(
        screen
            .harness
            .query_by_label_contains("Leave empty for no limit")
            .is_none(),
        "the help is behind the \u{24d8}, not under the field"
    );
    screen
        .harness
        .get_by_label("About max concurrent requests")
        .hover();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(
        "The most inference requests sent to this provider at once. Leave empty for no limit.",
    );
    assert!(screen.harness.query_all_by_value("3").next().is_some());
    assert!(sent.is_none());
    assert!(
        screen.harness.query_by_label("Save").is_none(),
        "the read-only provider has no form to save"
    );

    let (_, sent) = save_openai_limit(Some("12"));
    let sent = sent.expect("Save limit sent a command");
    assert_eq!(sent.name, "openai-work");
    assert_eq!(sent.max_concurrent_requests, Some(12));
    assert_eq!(sent.expected_revision.as_str(), "a".repeat(64));

    let (_, sent) = save_openai_limit(Some(""));
    assert_eq!(
        sent.expect("Save limit sent a command")
            .max_concurrent_requests,
        None
    );
}

// Given: the same read-only profile
// When: the cap is 0, negative, text, a fraction or beyond u32, and Save limit is pressed
// Then: nothing is sent and the field says why
#[test]
fn a_limit_that_is_not_a_whole_number_from_one_is_refused_for_a_read_only_provider() {
    for typed in ["0", "-1", "abc", "2.5", "4294967296"] {
        let (mut screen, sent) = save_openai_limit(Some(typed));
        assert!(sent.is_none(), "`{typed}` was sent");
        screen.capture(&format!("openai-limit-refused-{typed}"));
        screen
            .harness
            .get_by_label_contains("a whole number from 1 to");
    }
}

fn label_exists(screen: &Screen, role: egui::accesskit::Role, text: &str) -> bool {
    screen
        .harness
        .query_all_by_role_and_label(role, text)
        .next()
        .is_some()
}

// Given: read-only API-key providers, one whose key is in an environment variable and one in the
//        keyring
// When: each is opened, and the keyring one's credential line is hovered
// Then: the first says which variable holds its key, the second only that it is stored, and the
//       service and account show only on hover
#[test]
fn the_credential_line_names_the_variable_or_says_stored() {
    use egui::accesskit::Role;
    let stored = ProviderView {
        base_url: "https://api.openai.com/v1".into(),
        ..provider(
            "api-stored",
            ProviderKind::GithubCopilot,
            &["gpt-5"],
            keyring("work"),
        )
    };
    let (mut screen, _) = settings_with(stored);
    screen
        .harness
        .get_by_role_and_label(Role::Button, "api")
        .click();
    screen.harness.run_steps(8);
    screen.harness.get_by_label("Credential: $OPENAI_API_KEY");

    screen
        .harness
        .get_by_role_and_label(Role::Button, "api-stored")
        .click();
    screen.harness.run_steps(8);
    assert!(
        screen
            .harness
            .query_by_label_contains("account work")
            .is_none(),
        "the names are not painted"
    );
    screen.harness.get_by_label("Credential: Stored").hover();
    screen.harness.run_steps(6);
    screen
        .harness
        .get_by_label("Keyring \"evorch\", account work");
    screen.capture("credential-stored");
}

// Given: a read-only provider whose cap is being saved
// When: its Max concurrent requests field is hovered
// Then: it is off and says why
#[test]
fn the_limit_field_of_a_read_only_provider_says_it_is_saving() {
    use egui::accesskit::Role;
    let (mut screen, _) = save_openai_limit(Some("12"));
    assert!(limit_field(&screen).accesskit_node().is_disabled());
    limit_field(&screen).hover();
    screen.harness.run_steps(6);
    assert!(label_exists(&screen, Role::Label, "Saving…"));
}

// Given: a provider form being saved, and another whose settings can no longer be read
// When: the Max concurrent requests field of each is hovered
// Then: both are off, and only the first says it is saving: an unreadable list is not a wait
#[test]
fn the_limit_field_of_a_form_says_saving_only_while_it_saves() {
    use egui::accesskit::Role;
    use workbench_protocol::{
        events::UiEvent,
        namespaces::settings::{SettingsEvent, SettingsProblem},
    };
    let (mut screen, _) = settings("Providers");
    screen.harness.get_by_label("Add").click();
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Claude API")
        .click();
    screen.harness.run_steps(8);
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Env var")
        .click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Save").scroll_to_me();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Save").click();
    assert!(sent_save(screen.settle()).is_some());
    screen.harness.run_steps(6);
    limit_field(&screen).scroll_to_me();
    screen.harness.run_steps(4);
    assert!(limit_field(&screen).accesskit_node().is_disabled());
    limit_field(&screen).hover();
    screen.harness.run_steps(6);
    assert!(label_exists(&screen, Role::Label, "Saving…"));

    let (mut screen, _) = settings("Providers");
    let revision = SettingsRevision::new("b".repeat(64)).unwrap();
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
            revision: revision.clone(),
            applied_revision: Some(revision.clone()),
        }));
    screen.harness.run_steps(2);
    let replies: Vec<_> = screen
        .settle()
        .into_iter()
        .filter_map(|action| match action {
            Action::Feature(action) => {
                let mut unreadable = snapshot();
                unreadable.revision = revision.clone();
                unreadable.providers.clear();
                unreadable.problem = Some(SettingsProblem::InvalidConfig);
                matches!(
                    action.request,
                    FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
                )
                .then(|| {
                    (
                        action.feature,
                        action.tag,
                        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(
                            Box::new(unreadable),
                        )))),
                    )
                })
            }
            _ => None,
        })
        .collect();
    assert!(!replies.is_empty(), "the snapshot was read again");
    {
        let mut shared = screen.shared.lock().unwrap();
        for (feature, tag, reply) in replies {
            shared.features.reply(feature, tag, reply);
        }
    }
    screen.harness.run_steps(8);
    screen
        .harness
        .get_by_label_contains("Provider list unavailable");
    limit_field(&screen).scroll_to_me();
    screen.harness.run_steps(4);
    assert!(limit_field(&screen).accesskit_node().is_disabled());
    limit_field(&screen).hover();
    screen.harness.run_steps(6);
    assert!(!label_exists(&screen, Role::Label, "Saving…"));
}

fn limit_field(screen: &Screen) -> egui_kittest::Node<'_> {
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "Max concurrent requests")
}

fn stop_field<'a>(screen: &'a Screen, label: &'a str) -> egui_kittest::Node<'a> {
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::TextInput, label)
}

const STOP_PERCENT: &str = "Stop new runs at quota used";
const STOP_BALANCE: &str = "Stop new runs when balance is below";
const QUOTA_STILL_FETCHED: &str = "Quota is still fetched to enforce the stop rule";

/// Opens the provider `name` of `view` in Model Settings → Providers, scrolled to its REQUESTS.
fn open_for_stop_rules(view: ProviderView) -> Screen {
    let name = view.name.clone();
    let (mut screen, _) = settings_with(view);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, &name)
        .click();
    screen.harness.run_steps(8);
    stop_field(&screen, STOP_PERCENT).scroll_to_me();
    screen.harness.run_steps(4);
    screen
}

fn codex_with_rule(show_quota: bool, percent: Option<u8>) -> ProviderView {
    ProviderView {
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        show_quota,
        stop_at_quota_used_percent: percent,
        ..provider(
            "codex-work",
            ProviderKind::OpenaiCodex,
            &["gpt-5.3-codex"],
            CredentialRef::Keyring {
                service: "evorch".into(),
                account: "codex-work".into(),
            },
        )
    }
}

fn neuralwatt_with_rule(usd: Option<u32>) -> ProviderView {
    ProviderView {
        base_url: "https://api.neuralwatt.example.test/v1".into(),
        quota_supported: true,
        show_quota: true,
        stop_below_balance_usd: usd,
        ..provider(
            "nw",
            ProviderKind::Neuralwatt,
            &["nw-small"],
            CredentialRef::Env {
                var: "NEURALWATT_API_KEY".into(),
            },
        )
    }
}

fn stop_rules_of(
    sent: Option<Box<workbench_protocol::namespaces::settings::SaveProvider>>,
) -> (Option<u8>, Option<u32>) {
    use workbench_protocol::namespaces::settings::ProviderInput;
    match sent.expect("Save sent a provider").provider {
        ProviderInput::Codex {
            stop_at_quota_used_percent,
            stop_below_balance_usd,
            ..
        }
        | ProviderInput::Subscription {
            stop_at_quota_used_percent,
            stop_below_balance_usd,
            ..
        }
        | ProviderInput::OpenaiCompatible {
            stop_at_quota_used_percent,
            stop_below_balance_usd,
            ..
        } => (stop_at_quota_used_percent, stop_below_balance_usd),
        other => panic!("a quota provider was expected: {other:?}"),
    }
}

fn press_save(
    screen: &mut Screen,
) -> Option<Box<workbench_protocol::namespaces::settings::SaveProvider>> {
    screen.harness.get_by_label("Save").scroll_to_me();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Save").click();
    let sent = sent_save(screen.settle());
    screen.harness.run_steps(6);
    sent
}

// Given: a Codex provider with a stop rule of 90%
// When: its form is opened, the rule is changed, emptied and typed wrongly, and Save is pressed
// Then: the field starts from the saved rule, a change is sent as the typed number, an empty
//       field is sent as no rule, and a value that is not a whole number from 1 to 100 sends
//       nothing and says why under the field
#[test]
fn a_quota_used_rule_is_shown_changed_cleared_and_checked_in_the_provider_form() {
    let mut screen = open_for_stop_rules(codex_with_rule(true, Some(90)));
    stop_field(&screen, STOP_PERCENT);
    stop_field(&screen, STOP_BALANCE);
    assert!(screen.harness.query_all_by_value("90").next().is_some());
    assert!(
        !stop_field(&screen, STOP_PERCENT)
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        stop_field(&screen, STOP_BALANCE)
            .accesskit_node()
            .is_disabled(),
        "a Codex provider has no balance to judge"
    );
    screen
        .harness
        .get_by_label_contains("this provider reports no balance");
    screen.capture("stop-rule-codex-90");

    retype(&mut screen, STOP_PERCENT, "95");
    assert_eq!(stop_rules_of(press_save(&mut screen)), (Some(95), None));

    let mut screen = open_for_stop_rules(codex_with_rule(true, Some(90)));
    retype(&mut screen, STOP_PERCENT, "");
    screen.harness.key_press(egui::Key::Backspace);
    screen.harness.run_steps(4);
    assert_eq!(stop_rules_of(press_save(&mut screen)), (None, None));

    for typed in ["0", "101", "abc", "9.5", "-1"] {
        let mut screen = open_for_stop_rules(codex_with_rule(true, Some(90)));
        retype(&mut screen, STOP_PERCENT, typed);
        assert!(press_save(&mut screen).is_none(), "{typed} is not sent");
        screen.harness.get_by_label_contains("from 1 to 100");
    }
}

// Given: a Neuralwatt provider and a Custom endpoint
// When: their forms are opened
// Then: Neuralwatt takes a balance rule only (the quota used field is off and says it can't be
//       judged, and the balance is sent as typed with no quota-used value), and an endpoint that
//       reports no quota has both fields off with the reason
#[test]
fn only_the_rule_a_provider_can_judge_is_open_in_its_form() {
    let mut screen = open_for_stop_rules(neuralwatt_with_rule(Some(5)));
    assert!(
        stop_field(&screen, STOP_PERCENT)
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        !stop_field(&screen, STOP_BALANCE)
            .accesskit_node()
            .is_disabled()
    );
    screen.harness.get_by_label_contains("Can't judge");
    assert!(screen.harness.query_all_by_value("5").next().is_some());
    screen.capture("stop-rule-neuralwatt-5");
    retype(&mut screen, STOP_BALANCE, "12");
    assert_eq!(stop_rules_of(press_save(&mut screen)), (None, Some(12)));

    let mut screen = open_for_stop_rules(neuralwatt_with_rule(Some(5)));
    retype(&mut screen, STOP_BALANCE, "x");
    assert!(press_save(&mut screen).is_none());
    screen
        .harness
        .get_by_label_contains("whole number of dollars");

    let local = ProviderView {
        name: "my-endpoint".into(),
        ..provider(
            "my-endpoint",
            ProviderKind::OpenaiCompatible,
            &["model-large"],
            CredentialRef::Env {
                var: "LOCAL_KEY".into(),
            },
        )
    };
    let mut screen = open_for_stop_rules(local);
    assert!(
        stop_field(&screen, STOP_PERCENT)
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        stop_field(&screen, STOP_BALANCE)
            .accesskit_node()
            .is_disabled()
    );
    screen
        .harness
        .get_by_label_contains("this provider reports no quota");
    screen
        .harness
        .get_by_label_contains("this provider reports no balance");
    screen.capture("stop-rule-custom-unjudged");
}

// Given: a Codex provider whose Show quota switch is on or off, with and without a stop rule
// When: its form is opened, and the rule is typed in
// Then: the note that the quota is still fetched appears only with the switch off and a rule set
#[test]
fn the_form_says_the_quota_is_still_fetched_only_when_it_is_hidden_and_a_rule_is_set() {
    let mut screen = open_for_stop_rules(codex_with_rule(false, Some(90)));
    screen.harness.get_by_label_contains(QUOTA_STILL_FETCHED);
    screen.capture("stop-rule-quota-hidden");

    for (show_quota, percent) in [(true, Some(90)), (false, None), (true, None)] {
        let screen = open_for_stop_rules(codex_with_rule(show_quota, percent));
        assert!(
            screen
                .harness
                .query_by_label_contains(QUOTA_STILL_FETCHED)
                .is_none(),
            "show {show_quota}, rule {percent:?}"
        );
    }

    let mut screen = open_for_stop_rules(codex_with_rule(false, None));
    retype(&mut screen, STOP_PERCENT, "80");
    screen.harness.get_by_label_contains(QUOTA_STILL_FETCHED);
}

fn quota_with_routing(
    profile: &str,
    state: workbench_protocol::namespaces::diagnostics::QuotaRoutingState,
) -> workbench_protocol::namespaces::diagnostics::ProviderQuota {
    use workbench_protocol::namespaces::diagnostics::{
        ProviderQuota, QuotaProvider, QuotaRouting, QuotaState, QuotaUsedRule,
    };
    ProviderQuota {
        profile: profile.into(),
        provider: QuotaProvider::Codex,
        state: QuotaState::Ready,
        fetched_at_ms: Some(1),
        windows: Vec::new(),
        issue: None,
        hidden_from_status_bar: false,
        routing: Some(QuotaRouting {
            waiting: 0,
            state,
            used: Some(QuotaUsedRule {
                threshold_percent: 90,
                state,
                used_basis_points: Some(9_200),
            }),
            balance: None,
        }),
    }
}

// Given: the quotas the footer holds, with a Codex provider the stop rule has stopped
// When: Model Settings is opened over a snapshot that holds that provider
// Then: the settings feature is handed the same quotas the footer reads (no question of its own),
//       and the provider list draws them; a hover on a stopped row with two runs waiting for it
//       shows the whole line, which the narrow row cuts
#[test]
fn the_provider_list_reads_the_quotas_the_footer_holds() {
    use workbench_protocol::namespaces::diagnostics::{
        DiagnosticsQuery, DiagnosticsReply, ProviderQuotas, QuotaRoutingState,
    };
    let mut stopped = quota_with_routing("codex", QuotaRoutingState::Stopped);
    stopped.routing.as_mut().unwrap().waiting = 2;
    let quotas = ProviderQuotas {
        profiles: vec![stopped.clone()],
    };
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let _ = open(&mut screen, "Model Settings", |action| {
        match &action.request {
            FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {})) => {
                let mut with = snapshot();
                with.providers.push(codex_with_rule(true, Some(90)));
                Some(FeatureReply::Query(Ok(QueryReply::Settings(
                    SettingsReply::Settings(Box::new(with)),
                ))))
            }
            FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetProviderQuotas(_))) => {
                Some(FeatureReply::Query(Ok(QueryReply::Diagnostics(
                    DiagnosticsReply::ProviderQuotas(quotas.clone()),
                ))))
            }
            _ => auth_status(action),
        }
    });
    screen.harness.run_steps(8);
    {
        let mut shared = screen.shared.lock().unwrap();
        let held = shared
            .features
            .settings_mut()
            .expect("the settings feature")
            .quota_profiles()
            .to_vec();
        assert_eq!(held, vec![stopped]);
    }
    screen.capture("stop-rule-list-stopped");

    screen.harness.ctx.global_style_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    screen.harness.get_by_label("codex").hover();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label("■ Stopped · 2 waiting: quota 92% ≥ 90%");
    screen.capture("stop-rule-list-stopped-hover");
}

fn claude_plan_with_rule(quota_fetched: bool) -> ProviderView {
    ProviderView {
        base_url: "https://api.anthropic.com".into(),
        quota_supported: quota_fetched,
        show_quota: false,
        stop_at_quota_used_percent: Some(90),
        ..provider(
            "my-plan",
            ProviderKind::AnthropicSubscription,
            &["claude-sonnet-4-6"],
            CredentialRef::Keyring {
                service: "evorch".into(),
                account: "claude".into(),
            },
        )
    }
}

// Given: a Claude plan that fetches no quota (the agent-sdk backend) and one on the native
//        backend, each with Show quota off and a rule of 90% saved
// When: their forms are opened
// Then: the native plan's field is on, holds the rule and shows the note that the quota is still
//       fetched; the agent-sdk plan's field is off with the reason, and there is no note, because
//       nothing is fetched for a rule
#[test]
fn a_claude_plan_that_fetches_no_quota_has_its_quota_used_field_off() {
    let screen = open_for_stop_rules(claude_plan_with_rule(true));
    assert!(
        !stop_field(&screen, STOP_PERCENT)
            .accesskit_node()
            .is_disabled()
    );
    screen.harness.get_by_label_contains(QUOTA_STILL_FETCHED);

    let screen = open_for_stop_rules(claude_plan_with_rule(false));
    assert!(
        stop_field(&screen, STOP_PERCENT)
            .accesskit_node()
            .is_disabled()
    );
    screen.harness.get_by_label_contains("agent-sdk backend");
    assert!(
        screen
            .harness
            .query_all_by_label_contains(QUOTA_STILL_FETCHED)
            .next()
            .is_none()
    );
}

fn duplicate_open_form(screen: &mut Screen) {
    screen
        .harness
        .get_by_label("Duplicate provider")
        .scroll_to_me();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Duplicate provider").click();
    screen.harness.run_steps(8);
    stop_field(screen, STOP_PERCENT).scroll_to_me();
    screen.harness.run_steps(4);
}

// Given: a native Claude plan with a rule of 70% and Show quota off, and a Codex plan with a rule
// When: each is duplicated (the form is now a new provider) and saved without another edit
// Then: the Claude copy is a new plan on agent-sdk: its field is off with the reason, there is no
//       note, and the save is a new provider that sends no rule; the Codex copy keeps its rule
#[test]
fn a_duplicate_follows_what_its_new_provider_can_judge() {
    let mut screen = open_for_stop_rules(claude_plan_with_rule(true));
    duplicate_open_form(&mut screen);
    assert!(
        stop_field(&screen, STOP_PERCENT)
            .accesskit_node()
            .is_disabled()
    );
    screen.harness.get_by_label_contains("agent-sdk backend");
    assert!(
        screen
            .harness
            .query_all_by_label_contains(QUOTA_STILL_FETCHED)
            .next()
            .is_none()
    );
    screen.harness.get_by_label("Save").scroll_to_me();
    screen.harness.run_steps(4);
    let sent = press_save(&mut screen).expect("Save sent a provider");
    assert_eq!(sent.original_name, None);
    assert_eq!(stop_rules_of(Some(sent)), (None, None));

    let mut screen = open_for_stop_rules(codex_with_rule(true, Some(90)));
    duplicate_open_form(&mut screen);
    assert!(
        !stop_field(&screen, STOP_PERCENT)
            .accesskit_node()
            .is_disabled()
    );
    let sent = press_save(&mut screen).expect("Save sent a provider");
    assert_eq!(sent.original_name, None);
    assert_eq!(stop_rules_of(Some(sent)), (Some(90), None));
}
