//! Saving a Claude API (`type = "anthropic"`) profile through the production command path:
//! what the form owns is written, what it does not own stays, and a refused save writes nothing.
use super::*;

fn anthropic(name: &str, base_url: &str, credential: CredentialRef, ids: &[&str]) -> ProviderInput {
    ProviderInput::Anthropic {
        name: name.into(),
        base_url: base_url.into(),
        credential,
        models: ids.iter().map(|id| model(id, true)).collect(),
        excluded_models: vec![],
        default_model: ids[0].into(),
    }
}

fn env(var: &str) -> CredentialRef {
    CredentialRef::Env { var: var.into() }
}

fn keyring(account: &str) -> CredentialRef {
    CredentialRef::Keyring {
        service: "evorch".into(),
        account: account.into(),
    }
}

fn reload(text: &str) -> config::Config {
    config::Config::load_unresolved_with_file_text(
        &config::LoadOptions {
            user_config_dir: Some("/nonexistent/evorch-settings-test".into()),
            read_env: false,
            ..Default::default()
        },
        std::path::Path::new("/nonexistent/evorch-settings-test/config.toml"),
        text,
    )
    .unwrap()
}

const NEIGHBOUR: &str = "# the subscription next door\n\
[providers.claude]\n\
type = 'anthropic-subscription'\n\
credential = { type = 'keyring', service = 'evorch', account = 'claude' } # its login\n\
models = ['claude-sonnet-4-6']\n\
default_model = 'claude-sonnet-4-6'\n";

/// A hand-written profile in the spelling of `docs/providers.md`, plus keys the form does not own.
fn handwritten(head: &str) -> String {
    format!(
        "version = 3\n\
# my own note about the file\n\
[core.restart.targets.web]\n\
path = '/usr/bin/true'\n\
\n\
# the API profile\n\
[providers.work]\n\
{head}\
api_protocol = 'anthropic-messages' # explicit on purpose\n\
edit_tool = 'apply-patch'\n\
show_quota = false\n\
base_url = 'https://api.anthropic.com/v1'\n\
models = [{{ id = 'claude-sonnet-4-6', enabled = true, context_window = 200000, input_price = 3.0, effort_levels = ['low', 'high'] }}, 'claude-haiku-4-5']\n\
default_model = 'claude-sonnet-4-6'\n\
\n\
{NEIGHBOUR}"
    )
}

async fn edit(f: &mut Fixture, id: &str, original: &str, input: ProviderInput) -> OperationState {
    let expected = f.snapshot().revision;
    f.finish(
        id,
        SettingsCommand::SaveProvider(Box::new(SaveProvider {
            operation_id: op(id),
            expected_revision: expected,
            original_name: Some(original.into()),
            provider: input,
        })),
    )
    .await
}

// Given: a hand-written Claude API profile in each spelling (sugar, `provider_type`, an omitted
//        type, a credential sub-table), with keys the form does not own
// When: its Base URL is edited, then its credential is switched to the keyring and then renamed
// Then: the file reloads with only those values changed; `api_protocol`, `edit_tool`,
//       `show_quota`, the model detail, the neighbour and the comments stay, and the profile
//       never holds both spellings of its type or credential
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_of_a_claude_api_profile_keeps_what_the_form_does_not_own() {
    for head in [
        "type = 'anthropic'\napi_key_env = 'WORK_ANTHROPIC_KEY'\n",
        "provider_type = 'anthropic'\napi_key_env = 'WORK_ANTHROPIC_KEY'\n",
        "api_key_env = 'WORK_ANTHROPIC_KEY'\n",
        "type = 'anthropic'\ncredential = { type = 'env', var = 'WORK_ANTHROPIC_KEY' }\n",
    ] {
        let initial = handwritten(head);
        let mut f = Fixture::new(&initial);
        let before = reload(&initial);
        let models = ["claude-sonnet-4-6", "claude-haiku-4-5"];

        let state = edit(
            &mut f,
            "url",
            "work",
            with_window(anthropic(
                "work",
                "https://proxy.example.invalid/v1",
                env("WORK_ANTHROPIC_KEY"),
                &models,
            )),
        )
        .await;
        assert_eq!(
            state,
            OperationState::Ready,
            "{head}: {state:?} {:?}",
            f.message
        );
        let file = f.file();
        let after = reload(&file);
        assert_eq!(
            after.providers["work"].base_url,
            "https://proxy.example.invalid/v1"
        );
        assert_eq!(
            after.providers["work"].api_protocol, before.providers["work"].api_protocol,
            "{head}"
        );
        assert_eq!(
            after.providers["work"].edit_tool,
            before.providers["work"].edit_tool
        );
        assert_eq!(after.providers["work"].show_quota, Some(false));
        assert_eq!(
            after.providers["work"].credential,
            before.providers["work"].credential
        );
        assert_eq!(
            after.providers["work"].provider_type,
            before.providers["work"].provider_type
        );
        let sonnet = &after.providers["work"].models[0];
        assert_eq!(sonnet.context_window, Some(200_000), "{file}");
        assert_eq!(sonnet.input_price, Some(3.0));
        assert_eq!(
            sonnet.effort_levels.as_deref(),
            Some(&["low".to_owned(), "high".to_owned()][..])
        );
        assert_eq!(after.providers["claude"], before.providers["claude"]);
        for kept in [
            "# my own note about the file",
            "# the API profile",
            "# explicit on purpose",
            "# the subscription next door",
            "# its login",
            NEIGHBOUR,
        ] {
            assert!(file.contains(kept), "{head}: lost `{kept}`:\n{file}");
        }
        assert!(file.matches("[providers.work]").count() == 1, "{file}");

        // Env → keyring, under a new name.
        let state = edit(
            &mut f,
            "keyring",
            "work",
            with_window(anthropic(
                "work-2",
                "https://proxy.example.invalid/v1",
                keyring("work-account"),
                &models,
            )),
        )
        .await;
        assert_eq!(
            state,
            OperationState::Ready,
            "{head}: {state:?} {:?}",
            f.message
        );
        let file = f.file();
        let after = reload(&file);
        assert!(!after.providers.contains_key("work"), "{file}");
        let renamed = &after.providers["work-2"];
        assert_eq!(
            renamed.credential,
            config::CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "work-account".into()
            }
        );
        assert_eq!(renamed.api_protocol, before.providers["work"].api_protocol);
        assert_eq!(renamed.edit_tool, before.providers["work"].edit_tool);
        assert_eq!(renamed.show_quota, Some(false));
        assert_eq!(renamed.models[0].input_price, Some(3.0));
        assert!(
            !file.contains("WORK_ANTHROPIC_KEY"),
            "the old reference is gone:\n{file}"
        );
        assert!(!file.contains("api_key_env"), "{file}");
        assert!(
            file.contains("# explicit on purpose") && file.contains(NEIGHBOUR),
            "{file}"
        );
        let section = file
            .split("[providers.work-2]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .unwrap();
        let spellings = ["type =", "provider_type ="]
            .iter()
            .filter(|key| section.lines().any(|line| line.starts_with(**key)))
            .count();
        assert!(spellings <= 1, "{head}: the type is spelt once:\n{file}");

        // And back to an environment variable.
        let state = edit(
            &mut f,
            "env",
            "work-2",
            with_window(anthropic(
                "work-2",
                "https://proxy.example.invalid/v1",
                env("OTHER_ANTHROPIC_KEY"),
                &models,
            )),
        )
        .await;
        assert_eq!(state, OperationState::Ready, "{head}: {state:?}");
        let file = f.file();
        assert_eq!(
            reload(&file).providers["work-2"].credential,
            config::CredentialRefConfig::Env {
                var: "OTHER_ANTHROPIC_KEY".into()
            }
        );
        assert!(!file.contains("work-account"), "{file}");
    }
}

// Given: a hand-written Claude API profile / When: a save is stale, collides with another
// profile's name or would not pass the strict load / Then: it is refused and the file is the
// same bytes
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_claude_api_save_writes_nothing() {
    let initial = handwritten("type = 'anthropic'\napi_key_env = 'WORK_ANTHROPIC_KEY'\n");
    let mut f = Fixture::new(&initial);
    let input = anthropic(
        "work",
        "https://proxy.example.invalid/v1",
        env("WORK_ANTHROPIC_KEY"),
        &["claude-sonnet-4-6"],
    );

    let stale = f.snapshot().revision;
    assert_eq!(
        f.save_document("bump", &format!("{initial}# bumped\n"))
            .await,
        OperationState::Ready
    );
    let after_bump = f.file();
    let state = f
        .finish(
            "stale",
            SettingsCommand::SaveProvider(Box::new(SaveProvider {
                operation_id: op("stale"),
                expected_revision: stale,
                original_name: Some("work".into()),
                provider: input.clone(),
            })),
        )
        .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert_eq!(f.file(), after_bump);

    let state = edit(
        &mut f,
        "collide",
        "work",
        anthropic(
            "claude",
            "https://proxy.example.invalid/v1",
            env("WORK_ANTHROPIC_KEY"),
            &["claude-sonnet-4-6"],
        ),
    )
    .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert_eq!(f.file(), after_bump);

    let state = edit(
        &mut f,
        "bad-var",
        "work",
        anthropic(
            "work",
            "https://proxy.example.invalid/v1",
            env("not a variable name"),
            &["claude-sonnet-4-6"],
        ),
    )
    .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert!(
        !f.message
            .clone()
            .unwrap_or_default()
            .contains("not a variable name"),
        "the rejected value is not quoted: {:?}",
        f.message
    );
    assert_eq!(f.file(), after_bump);

    // A key the loader would refuse is not saved over: the file stays as it was.
    let unknown = format!("{after_bump}[providers.work.not_a_setting]\nvalue = 1\n");
    std::fs::write(f.dir.path().join("config.toml"), &unknown).unwrap();
    let state = edit(&mut f, "unknown", "work", input).await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert_eq!(f.file(), unknown);
}

// Given: a profile of another type under the name an edit names
// When: a Claude API input is saved over it
// Then: it becomes an Anthropic profile with the Anthropic default protocol; the explicit
//       `api_protocol` of the old type is not carried over
#[tokio::test(flavor = "multi_thread")]
async fn a_claude_api_save_does_not_carry_the_protocol_of_another_type() {
    let initial = "version = 3\n\
[providers.work]\n\
type = 'openai-compatible'\n\
api_protocol = 'openai-completions'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'WORK_KEY'\n\
models = ['m']\n\
default_model = 'm'\n";
    let mut f = Fixture::new(initial);
    let state = edit(
        &mut f,
        "convert",
        "work",
        anthropic(
            "work",
            "https://api.anthropic.com/v1",
            env("WORK_ANTHROPIC_KEY"),
            &["claude-sonnet-4-6"],
        ),
    )
    .await;
    assert_eq!(state, OperationState::Ready, "{state:?} {:?}", f.message);
    let file = f.file();
    let work = &reload(&file).providers["work"];
    assert_eq!(work.provider_type, config::ProviderTypeConfig::Anthropic);
    assert_eq!(
        work.api_protocol,
        config::ApiProtocolConfig::AnthropicMessages,
        "{file}"
    );
    assert!(!file.contains("openai-completions"), "{file}");
}

// Given: an empty file / When: a Claude API provider is added with each kind of credential
// Then: it is written as `type = "anthropic"` naming only the reference, and the value a user
//       would later store from the Account card never appears in the file or in the operation
#[tokio::test(flavor = "multi_thread")]
async fn a_new_claude_api_provider_is_written_with_a_reference_only() {
    let secret = format!("{}-{}", "dummy", "secret-value");
    let mut f = Fixture::new("version = 3\n");
    for (id, name, credential) in [
        ("env", "claude-api", env("ANTHROPIC_API_KEY")),
        ("ring", "claude-api-2", keyring("claude-api-2")),
    ] {
        let revision = f.snapshot().revision;
        let state = f
            .finish(
                id,
                save_provider(
                    id,
                    revision,
                    anthropic(
                        name,
                        "https://api.anthropic.com/v1",
                        credential,
                        &["claude-sonnet-4-6"],
                    ),
                ),
            )
            .await;
        assert_eq!(
            state,
            OperationState::Ready,
            "{id}: {state:?} {:?}",
            f.message
        );
    }
    let file = f.file();
    let config = reload(&file);
    assert_eq!(
        config.providers["claude-api"].provider_type,
        config::ProviderTypeConfig::Anthropic
    );
    assert_eq!(
        config.providers["claude-api"].credential,
        config::CredentialRefConfig::Env {
            var: "ANTHROPIC_API_KEY".into()
        }
    );
    assert_eq!(
        config.providers["claude-api-2"].credential,
        config::CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: "claude-api-2".into()
        }
    );
    assert!(file.contains("type = \"anthropic\""), "{file}");
    assert!(!file.contains(&secret));
    let snapshot = f.snapshot();
    let wire = serde_json::to_string(&snapshot).unwrap();
    assert!(!wire.contains(&secret));
    assert!(
        snapshot
            .providers
            .iter()
            .any(|view| view.kind == ProviderKind::Anthropic)
    );
}

const DROP_IN_BASE: &str = "version = 3\n\
[providers.work]\n\
type = 'anthropic'\n\
api_key_env = 'WORK_ANTHROPIC_KEY'\n\
base_url = 'https://api.anthropic.com/v1'\n\
models = [{ id = 'claude-sonnet-4-6', enabled = true, context_window = 200000, input_price = 3.0 }, 'claude-haiku-4-5']\n\
default_model = 'claude-sonnet-4-6'\n\
excluded_models = [] # nothing excluded on purpose\n";

// Given: a Claude API profile whose models and default model a drop-in overrides with other ids
// When: only its Base URL is edited and saved, with the models the form showed (the drop-in's)
// Then: the file keeps its own models (ids, prices, context window) and default model, with
//       `excluded_models = []` and its comment; the effective models are still the drop-in's
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_of_something_else_does_not_write_the_models_a_drop_in_overrides() {
    let mut f = Fixture::new(DROP_IN_BASE);
    let drop_ins = f.dir.path().join("config.d");
    std::fs::create_dir(&drop_ins).unwrap();
    std::fs::write(
        drop_ins.join("opus.toml"),
        "[providers.work]\nmodels = ['claude-opus-4-7']\ndefault_model = 'claude-opus-4-7'\n",
    )
    .unwrap();
    let refreshed = f
        .finish(
            "refresh",
            SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: op("refresh"),
            }),
        )
        .await;
    assert_eq!(refreshed, OperationState::Ready);
    let view = f
        .snapshot()
        .providers
        .into_iter()
        .find(|view| view.name == "work")
        .unwrap();
    assert_eq!(
        view.default_model, "claude-opus-4-7",
        "the form shows the drop-in"
    );
    let state = edit(
        &mut f,
        "drop-in",
        "work",
        anthropic(
            "work",
            "https://proxy.example.invalid/v1",
            env("WORK_ANTHROPIC_KEY"),
            &["claude-opus-4-7"],
        ),
    )
    .await;
    assert_eq!(state, OperationState::Ready, "{state:?} {:?}", f.message);
    let file = f.file();
    let saved = reload(&file);
    let work = &saved.providers["work"];
    assert_eq!(work.base_url, "https://proxy.example.invalid/v1");
    assert_eq!(work.default_model, "claude-sonnet-4-6", "{file}");
    assert_eq!(work.models.len(), 2, "{file}");
    assert_eq!(work.models[0].id, "claude-sonnet-4-6");
    assert_eq!(work.models[0].context_window, Some(200_000));
    assert_eq!(work.models[0].input_price, Some(3.0));
    assert!(
        file.contains("excluded_models = [] # nothing excluded on purpose"),
        "{file}"
    );
    assert!(
        !file.contains("claude-opus-4-7"),
        "the drop-in's ids stay out of the file:\n{file}"
    );
    let layered = config::Config::load_unresolved(&config::LoadOptions {
        user_config_dir: Some(f.dir.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(layered.providers["work"].default_model, "claude-opus-4-7");
    assert_eq!(layered.providers["work"].models[0].id, "claude-opus-4-7");
}

// Given: a Claude API profile and a form that edits only its Base URL
// When: it is saved / Then: the models, default model and `excluded_models = []` are not rewritten
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_of_the_base_url_leaves_the_model_keys_as_written() {
    let mut f = Fixture::new(DROP_IN_BASE);
    let mut input = anthropic(
        "work",
        "https://proxy.example.invalid/v1",
        env("WORK_ANTHROPIC_KEY"),
        &["claude-sonnet-4-6", "claude-haiku-4-5"],
    );
    if let ProviderInput::Anthropic { models, .. } = &mut input {
        models[0].context_override = Some(200_000);
    }
    let state = edit(&mut f, "base-url", "work", input).await;
    assert_eq!(state, OperationState::Ready, "{state:?} {:?}", f.message);
    assert_eq!(
        f.file(),
        DROP_IN_BASE.replace(
            "'https://api.anthropic.com/v1'",
            "\"https://proxy.example.invalid/v1\""
        )
    );
}

// Given: a Claude API profile whose credential is a `[providers.work.credential]` sub-table
// When: the credential is switched to another variable and then to the keyring
// Then: the sub-table is replaced, not kept beside the new reference, and the rest stays
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_sub_table_is_replaced_by_the_new_reference() {
    let initial = "version = 3\n\
[providers.work]\n\
type = 'anthropic'\n\
api_protocol = 'anthropic-messages' # explicit on purpose\n\
base_url = 'https://api.anthropic.com/v1'\n\
models = ['claude-sonnet-4-6']\n\
default_model = 'claude-sonnet-4-6'\n\
\n\
[providers.work.credential]\n\
type = 'env'\n\
var = 'WORK_ANTHROPIC_KEY'\n";
    let mut f = Fixture::new(initial);
    let models = ["claude-sonnet-4-6"];
    let url = "https://api.anthropic.com/v1";
    for (id, credential, expected) in [
        (
            "other-var",
            env("OTHER_ANTHROPIC_KEY"),
            config::CredentialRefConfig::Env {
                var: "OTHER_ANTHROPIC_KEY".into(),
            },
        ),
        (
            "ring",
            keyring("work-account"),
            config::CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "work-account".into(),
            },
        ),
    ] {
        let state = edit(
            &mut f,
            id,
            "work",
            anthropic("work", url, credential, &models),
        )
        .await;
        assert_eq!(
            state,
            OperationState::Ready,
            "{id}: {state:?} {:?}",
            f.message
        );
        let file = f.file();
        assert_eq!(
            reload(&file).providers["work"].credential,
            expected,
            "{file}"
        );
        assert!(!file.contains("[providers.work.credential]"), "{file}");
        assert!(!file.contains("WORK_ANTHROPIC_KEY"), "{file}");
        assert!(
            file.contains("api_protocol = 'anthropic-messages' # explicit on purpose"),
            "{file}"
        );
    }
}

/// The form sends the context window it showed for a model; the first model of the hand-written
/// profile has one.
fn with_window(mut input: ProviderInput) -> ProviderInput {
    if let ProviderInput::Anthropic { models, .. } = &mut input {
        models[0].context_override = Some(200_000);
    }
    input
}
