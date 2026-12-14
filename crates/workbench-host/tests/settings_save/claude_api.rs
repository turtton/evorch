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
        max_concurrent_requests: None,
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

pub(super) async fn edit(
    f: &mut Fixture,
    id: &str,
    original: &str,
    input: ProviderInput,
) -> OperationState {
    let expected = f.snapshot().revision;
    f.finish(
        id,
        SettingsCommand::SaveProvider(Box::new(SaveProvider {
            sign_in: None,
            api_key: None,
            operation_id: op(id),
            expected_revision: expected,
            original_name: Some(original.into()),
            provider: input,
            management_key: None,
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
                sign_in: None,
                api_key: None,
                operation_id: op("stale"),
                expected_revision: stale,
                original_name: Some("work".into()),
                provider: input.clone(),
                management_key: None,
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

const INCLUDE_ALL: &str = "include = [\"config.d/*.toml\"]\n";

/// Writes the drop-in `name.toml` and has the core read the configuration again, so that the
/// next snapshot is the one the form would be opened from.
pub(super) async fn drop_in(f: &mut Fixture, name: &str, text: &str) {
    let main_file = f.dir.path().join("config.toml");
    let main = std::fs::read_to_string(&main_file).unwrap();
    if !main.starts_with(INCLUDE_ALL) {
        std::fs::write(&main_file, format!("{INCLUDE_ALL}{main}")).unwrap();
    }
    let dir = f.dir.path().join("config.d");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.toml")), text).unwrap();
    let id = format!("refresh-{name}");
    let state = f
        .finish(
            &id,
            SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: op(&id),
            }),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
}

fn layered(f: &Fixture) -> config::Config {
    config::Config::load_unresolved(&config::LoadOptions {
        user_config_dir: Some(f.dir.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap()
}

/// The bytes of every file of the configuration, to see that a refused save wrote none.
pub(super) fn all_files(f: &Fixture) -> Vec<(String, Vec<u8>)> {
    let mut files = vec![(
        "config.toml".to_owned(),
        std::fs::read(f.dir.path().join("config.toml")).unwrap(),
    )];
    if let Ok(entries) = std::fs::read_dir(f.dir.path().join("config.d")) {
        let mut entries: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
        entries.sort();
        for path in entries {
            files.push((path.display().to_string(), std::fs::read(&path).unwrap()));
        }
    }
    files
}

pub(super) fn failed_with(state: &OperationState, f: &Fixture, needles: &[&str]) {
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    let message = f.message.clone().unwrap_or_default();
    for needle in needles {
        assert!(message.contains(needle), "`{needle}` is not in `{message}`");
    }
}

// Given: a Claude API profile that a drop-in overrides, and the form showing the drop-in's values
// When: it is renamed (the drop-in cannot be renamed along with it)
// Then: the save is refused naming `providers.work` and the other layer; every file keeps its
//       bytes, and the configuration still has `work` with the drop-in's models and no new name
#[tokio::test(flavor = "multi_thread")]
async fn a_claude_api_profile_a_drop_in_overrides_is_not_renamed_in_the_main_file_alone() {
    let mut f = Fixture::new(DROP_IN_BASE);
    drop_in(
        &mut f,
        "opus",
        "[providers.work]\nmodels = ['claude-opus-4-7']\ndefault_model = 'claude-opus-4-7'\n",
    )
    .await;
    let before = all_files(&f);
    let state = edit(
        &mut f,
        "rename",
        "work",
        anthropic(
            "work-renamed",
            "https://api.anthropic.com/v1",
            env("WORK_ANTHROPIC_KEY"),
            &["claude-opus-4-7"],
        ),
    )
    .await;
    failed_with(&state, &f, &["providers.work", "included file"]);
    assert_eq!(all_files(&f), before);
    let config = layered(&f);
    assert_eq!(config.providers["work"].default_model, "claude-opus-4-7");
    assert!(!config.providers.contains_key("work-renamed"));
    let message = f.message.clone().unwrap_or_default();
    assert!(!message.contains("WORK_ANTHROPIC_KEY"), "{message}");
}

const TWO_PROFILES: &str = "version = 3\n\
# the profile that is renamed\n\
[providers.work]\n\
type = 'anthropic'\n\
api_protocol = 'anthropic-messages' # explicit on purpose\n\
base_url = 'https://api.anthropic.com/v1'\n\
credential = { type = 'keyring', service = 'evorch', account = 'work' } # the keychain entry\n\
models = [{ id = 'claude-sonnet-4-6', enabled = true, input_price = 3.0 }]\n\
default_model = 'claude-sonnet-4-6'\n\
\n\
[providers.other]\n\
type = 'anthropic'\n\
api_key_env = 'OTHER_ANTHROPIC_KEY'\n\
models = ['claude-haiku-4-5']\n\
default_model = 'claude-haiku-4-5'\n";

// Given: a Claude API profile that a drop-in also defines, in each way a drop-in can (its models
//        and default model, one value the main file repeats, its Base URL and credential), and
//        the form showing the merged values
// When: the profile is saved under the same name: the Base URL edited, a model's Context edited,
//       or its models edited
// Then: each save is refused before anything is written, naming `providers.work` and the drop-in
//       file; the main file and the drop-in keep their bytes and the effective values stay
#[tokio::test(flavor = "multi_thread")]
async fn a_claude_api_profile_another_layer_defines_is_not_saved_from_the_screen() {
    for (drop_in_text, effective_default) in [
        (
            "[providers.work]\nmodels = ['claude-opus-4-7']\ndefault_model = 'claude-opus-4-7'\n",
            "claude-opus-4-7",
        ),
        (
            "[providers.work]\ndefault_model = 'claude-sonnet-4-6'\n",
            "claude-sonnet-4-6",
        ),
        (
            "[providers.work]\nmax_concurrent_requests = 2\n",
            "claude-sonnet-4-6",
        ),
        (
            "[providers.work]\nbase_url = 'https://gateway.example.invalid/v1'\napi_key_env = 'GATEWAY_ANTHROPIC_KEY'\n",
            "claude-sonnet-4-6",
        ),
    ] {
        let mut f = Fixture::new(DROP_IN_BASE);
        drop_in(&mut f, "layer", drop_in_text).await;
        let shown = f
            .snapshot()
            .providers
            .into_iter()
            .find(|view| view.name == "work")
            .unwrap();
        assert_eq!(shown.default_model, effective_default);
        let ids: Vec<&str> = shown.models.iter().map(|model| model.id.as_str()).collect();
        let base_url = shown.base_url.clone();
        let credential = shown.credential.clone();
        let before = all_files(&f);
        for id in ["url", "context", "models"] {
            let mut input = anthropic("work", &base_url, credential.clone(), &ids);
            if let ProviderInput::Anthropic {
                models,
                default_model,
                ..
            } = &mut input
            {
                default_model.clone_from(&shown.default_model);
                match id {
                    "context" => models[0].context_override = Some(300_000),
                    "models" => models.push(model("claude-extra-9", true)),
                    _ => {}
                }
            }
            let state = edit(&mut f, id, "work", input).await;
            failed_with(
                &state,
                &f,
                &["providers.work", "included file", "layer.toml"],
            );
            let message = f.message.clone().unwrap_or_default();
            for secret in [
                "WORK_ANTHROPIC_KEY",
                "GATEWAY_ANTHROPIC_KEY",
                "claude-sonnet-4-6",
            ] {
                assert!(!message.contains(secret), "{message}");
            }
            assert_eq!(all_files(&f), before, "{id}");
        }
        let config = layered(&f);
        assert_eq!(config.providers["work"].default_model, effective_default);
    }
}

// Given: a config.d file the include list does not name, defining the same profile
// When: the profile is renamed
// Then: it is saved: a file that is not read is not another layer
#[tokio::test(flavor = "multi_thread")]
async fn an_unlisted_config_d_file_does_not_stop_a_rename() {
    let mut f = Fixture::new(TWO_PROFILES);
    let dir = f.dir.path().join("config.d");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("work.toml"),
        "[providers.work]\ndefault_model = 'claude-opus-4-7'\nmodels = ['claude-opus-4-7']\n",
    )
    .unwrap();
    let input = anthropic(
        "work-renamed",
        "https://api.anthropic.com/v1",
        keyring("work"),
        &["claude-sonnet-4-6"],
    );
    let state = edit(&mut f, "rename-unlisted", "work", input).await;
    assert_eq!(state, OperationState::Ready, "{state:?} {:?}", f.message);
    assert!(f.file().contains("work-renamed"));
}

// Given: a drop-in that overrides another provider only
// When: a Claude API profile is renamed
// Then: it is saved; the new name keeps the price, the comments and the credential spelling, and
//       the old name is gone from the configuration
#[tokio::test(flavor = "multi_thread")]
async fn a_drop_in_of_another_provider_does_not_stop_a_rename() {
    let mut f = Fixture::new(TWO_PROFILES);
    drop_in(
        &mut f,
        "other",
        "[providers.other]\nmodels = ['claude-opus-4-7']\ndefault_model = 'claude-opus-4-7'\n",
    )
    .await;
    let mut input = anthropic(
        "work-renamed",
        "https://api.anthropic.com/v1",
        keyring("work"),
        &["claude-sonnet-4-6"],
    );
    if let ProviderInput::Anthropic { models, .. } = &mut input {
        models[0].context_override = None;
    }
    let state = edit(&mut f, "rename-ok", "work", input).await;
    assert_eq!(state, OperationState::Ready, "{state:?} {:?}", f.message);
    let again = edit(
        &mut f,
        "edit-after",
        "work-renamed",
        anthropic(
            "work-renamed",
            "https://proxy.example.invalid/v1",
            keyring("work"),
            &["claude-sonnet-4-6"],
        ),
    )
    .await;
    assert_eq!(again, OperationState::Ready, "{again:?} {:?}", f.message);
    let file = f.file();
    for kept in [
        "# the profile that is renamed",
        "# explicit on purpose",
        "# the keychain entry",
        "credential = { type = 'keyring', service = 'evorch', account = 'work' }",
        "input_price = 3.0",
    ] {
        assert!(file.contains(kept), "lost `{kept}`:\n{file}");
    }
    let config = layered(&f);
    assert!(!config.providers.contains_key("work"), "{file}");
    assert_eq!(
        config.providers["work-renamed"].models[0].input_price,
        Some(3.0)
    );
    assert_eq!(config.providers["other"].default_model, "claude-opus-4-7");
}

// Given: a drop-in that defines the profile's old name in some way
// When: the profile is renamed
// Then: the save is refused whether the drop-in repeats a value of the main file, defines the
//       profile on its own, or the new name is taken by a drop-in; no file changes
#[tokio::test(flavor = "multi_thread")]
async fn no_form_of_another_layer_slips_past_the_rename_check() {
    let renamed = |name: &str, var: &str| {
        anthropic(
            name,
            "https://api.anthropic.com/v1",
            env(var),
            &["claude-sonnet-4-6"],
        )
    };

    // The drop-in repeats a value the main file has.
    let mut f = Fixture::new(DROP_IN_BASE);
    drop_in(
        &mut f,
        "same",
        "[providers.work]\ndefault_model = 'claude-sonnet-4-6'\n",
    )
    .await;
    let before = all_files(&f);
    let state = edit(
        &mut f,
        "same-value",
        "work",
        renamed("work-renamed", "WORK_ANTHROPIC_KEY"),
    )
    .await;
    failed_with(&state, &f, &["providers.work"]);
    assert_eq!(all_files(&f), before);

    // The profile is defined by a drop-in alone.
    let mut f = Fixture::new(TWO_PROFILES);
    drop_in(
        &mut f,
        "only",
        "[providers.droponly]\ntype = 'anthropic'\napi_key_env = 'DROP_ONLY_KEY'\nmodels = ['claude-sonnet-4-6']\ndefault_model = 'claude-sonnet-4-6'\n",
    )
    .await;
    let before = all_files(&f);
    let state = edit(
        &mut f,
        "drop-only",
        "droponly",
        renamed("renamed", "DROP_ONLY_KEY"),
    )
    .await;
    failed_with(&state, &f, &["providers.droponly"]);
    assert_eq!(all_files(&f), before);
    assert!(layered(&f).providers.contains_key("droponly"));

    // The new name is already defined in another layer.
    drop_in(
        &mut f,
        "taken",
        "[providers.taken]\ntype = 'anthropic'\napi_key_env = 'TAKEN_KEY'\nmodels = ['claude-sonnet-4-6']\ndefault_model = 'claude-sonnet-4-6'\n",
    )
    .await;
    let before = all_files(&f);
    let state = edit(
        &mut f,
        "taken",
        "work",
        renamed("taken", "OTHER_ANTHROPIC_KEY"),
    )
    .await;
    failed_with(&state, &f, &["taken"]);
    assert_eq!(all_files(&f), before);
}

/// The form sends the context window it showed for a model; the first model of the hand-written
/// profile has one.
fn with_window(mut input: ProviderInput) -> ProviderInput {
    if let ProviderInput::Anthropic { models, .. } = &mut input {
        models[0].context_override = Some(200_000);
    }
    input
}

async fn edit_from(
    f: &mut Fixture,
    id: &str,
    expected: SettingsRevision,
    original: &str,
    input: ProviderInput,
) -> OperationState {
    f.finish(
        id,
        SettingsCommand::SaveProvider(Box::new(SaveProvider {
            sign_in: None,
            api_key: None,
            operation_id: op(id),
            expected_revision: expected,
            original_name: Some(original.into()),
            provider: input,
            management_key: None,
        })),
    )
    .await
}

// Given: a Claude API profile a drop-in defines, and a save the screen was refused
// When: the drop-in is removed and Save is pressed again from the same form (which still holds
//       the drop-in's values), and then the form is opened again and saved
// Then: the first save is refused as stale and `config.toml` keeps its bytes; the second saves
//       what the reopened form shows, and the main file's own models stay
#[tokio::test(flavor = "multi_thread")]
async fn a_form_opened_before_a_drop_in_went_away_is_stale() {
    let mut f = Fixture::new(DROP_IN_BASE);
    drop_in(
        &mut f,
        "opus",
        "[providers.work]\nmodels = ['claude-opus-4-7']\ndefault_model = 'claude-opus-4-7'\n",
    )
    .await;
    let opened = f.snapshot();
    let shown = opened
        .providers
        .iter()
        .find(|view| view.name == "work")
        .unwrap()
        .clone();
    assert_eq!(shown.default_model, "claude-opus-4-7");
    let form = |base_url: &str| {
        anthropic(
            "work",
            base_url,
            shown.credential.clone(),
            &["claude-opus-4-7"],
        )
    };
    let refused = edit_from(
        &mut f,
        "defined-elsewhere",
        opened.revision.clone(),
        "work",
        form("https://proxy.example.invalid/v1"),
    )
    .await;
    failed_with(&refused, &f, &["providers.work", "included file"]);
    assert_eq!(f.file(), format!("{INCLUDE_ALL}{DROP_IN_BASE}"));

    std::fs::remove_file(f.dir.path().join("config.d/opus.toml")).unwrap();
    let before = all_files(&f);
    let stale = edit_from(
        &mut f,
        "stale",
        opened.revision,
        "work",
        form("https://proxy.example.invalid/v1"),
    )
    .await;
    assert!(
        matches!(
            stale,
            OperationState::Failed {
                code: ErrorCode::StaleRevision
            }
        ),
        "{stale:?} {:?}",
        f.message
    );
    assert_eq!(all_files(&f), before);
    assert_eq!(f.file(), format!("{INCLUDE_ALL}{DROP_IN_BASE}"));

    let refresh = f
        .finish(
            "refresh-after",
            SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: op("refresh-after"),
            }),
        )
        .await;
    assert_eq!(refresh, OperationState::Ready);
    let reopened = f.snapshot();
    let shown = reopened
        .providers
        .iter()
        .find(|view| view.name == "work")
        .unwrap()
        .clone();
    assert_eq!(shown.default_model, "claude-sonnet-4-6");
    let ids: Vec<&str> = shown.models.iter().map(|model| model.id.as_str()).collect();
    let mut input = anthropic(
        "work",
        "https://proxy.example.invalid/v1",
        shown.credential.clone(),
        &ids,
    );
    if let ProviderInput::Anthropic { models, .. } = &mut input {
        models[0].context_override = Some(200_000);
    }
    let saved = edit_from(&mut f, "reopened", reopened.revision, "work", input).await;
    assert_eq!(saved, OperationState::Ready, "{saved:?} {:?}", f.message);
    let file = f.file();
    assert!(file.contains("claude-haiku-4-5"), "{file}");
    assert!(file.contains("proxy.example.invalid"), "{file}");
    assert!(!file.contains("claude-opus-4-7"), "{file}");
}

// Given: a single-file configuration with a model tool description of the profile
// When: the profile is edited / Then: it is saved (the description is no reference to a profile
//       that is gone) and the description stays
#[tokio::test(flavor = "multi_thread")]
async fn a_model_tool_description_does_not_stop_a_single_file_edit() {
    let text = format!(
        "{DROP_IN_BASE}\n[model_tool_descriptions.work.claude-sonnet-4-6]\nbash = 'Run a command.'\n"
    );
    let mut f = Fixture::new(&text);
    let state = edit(
        &mut f,
        "described",
        "work",
        anthropic(
            "work",
            "https://proxy.example.invalid/v1",
            env("WORK_ANTHROPIC_KEY"),
            &["claude-sonnet-4-6", "claude-haiku-4-5"],
        ),
    )
    .await;
    assert_eq!(state, OperationState::Ready, "{state:?} {:?}", f.message);
    let file = f.file();
    assert!(file.contains("proxy.example.invalid"), "{file}");
    assert!(
        file.contains("[model_tool_descriptions.work.claude-sonnet-4-6]"),
        "{file}"
    );
}
