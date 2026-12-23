//! The request limit of a provider (`max_concurrent_requests`) through the production command
//! path: a provider of a type the form cannot write back has its own command, and no save copies,
//! changes or removes a limit that a layer other than the file itself defines.
use super::claude_api::{drop_in, edit};
use super::*;

const OPENAI: &str = "version = 3\n\
# the OpenAI profile\n\
[providers.api]\n\
type = 'openai'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['gpt-5']\n\
default_model = 'gpt-5'\n\
\n\
[providers.local]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['m']\n\
default_model = 'm'\n";

fn limit_command(
    id: &str,
    expected: SettingsRevision,
    name: &str,
    limit: Option<u32>,
) -> SettingsCommand {
    SettingsCommand::SaveProviderRequestLimit(SaveProviderRequestLimit {
        operation_id: op(id),
        expected_revision: expected,
        name: name.into(),
        max_concurrent_requests: limit,
    })
}

async fn set_limit(f: &mut Fixture, id: &str, name: &str, limit: Option<u32>) -> OperationState {
    let expected = f.snapshot().revision;
    f.finish(id, limit_command(id, expected, name, limit)).await
}

fn limit_of(f: &Fixture, name: &str) -> Option<u32> {
    f.snapshot()
        .providers
        .into_iter()
        .find(|p| p.name == name)
        .unwrap()
        .max_concurrent_requests
}

// Given: an OpenAI API profile, a type the provider form does not write back
// When: its limit is set, set to the same value, changed and removed
// Then: only the key is written (comments and other keys stay), the same value writes nothing,
//       a change applies itself with a reload and an unchanged save does not
#[tokio::test(flavor = "multi_thread")]
async fn the_limit_of_a_provider_the_form_cannot_write_is_set_and_removed_on_its_own() {
    let mut f = Fixture::new(OPENAI);
    let reload = f
        .finish(
            "reload-0",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-0"),
            }),
        )
        .await;
    assert_eq!(reload, OperationState::Ready);
    assert!(applied(&f));

    assert_eq!(
        set_limit(&mut f, "set", "api", Some(4)).await,
        OperationState::Ready
    );
    assert!(
        f.file().contains("max_concurrent_requests = 4"),
        "{}",
        f.file()
    );
    assert!(f.file().contains("# the OpenAI profile"));
    assert_eq!(limit_of(&f, "api"), Some(4));
    assert_eq!(limit_of(&f, "local"), None);
    assert!(
        !f.snapshot().pending_apply(),
        "the save applied the new limit"
    );
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 2);

    let written = f.file();
    let revision = f.snapshot().revision;
    assert_eq!(
        set_limit(&mut f, "same", "api", Some(4)).await,
        OperationState::Ready
    );
    assert_eq!(
        f.reload.calls.load(Ordering::SeqCst),
        2,
        "an unchanged value reloads nothing"
    );
    assert_eq!(f.file(), written, "the same value writes nothing");
    assert_eq!(f.snapshot().revision, revision);

    assert_eq!(
        set_limit(&mut f, "change", "api", Some(7)).await,
        OperationState::Ready
    );
    assert_eq!(limit_of(&f, "api"), Some(7));
    assert_eq!(
        set_limit(&mut f, "remove", "api", None).await,
        OperationState::Ready
    );
    assert_eq!(f.file(), OPENAI);
    assert_eq!(limit_of(&f, "api"), None);
}

// Given: the same file
// When: the limit is 0, the provider does not exist, or the revision is old
// Then: each is refused and nothing is written
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_save_that_is_not_valid_writes_nothing() {
    let mut f = Fixture::new(OPENAI);
    let revision = f.snapshot().revision;
    let refused = f
        .run(limit_command("zero", revision.clone(), "api", Some(0)))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);

    let state = set_limit(&mut f, "missing", "nobody", Some(2)).await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");

    assert_eq!(
        set_limit(&mut f, "ok", "api", Some(2)).await,
        OperationState::Ready
    );
    let before = f.file();
    let state = f
        .finish("stale", limit_command("stale", revision, "api", Some(3)))
        .await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::StaleRevision
        }
    );
    assert_eq!(f.file(), before);
}

// Given: a limit that a drop-in defines for each of two providers
// When: the provider is saved from its form without a change of the limit, then with another one,
//       then with none, and the limit command does the same
// Then: the file never takes the drop-in's value, and a change or removal is refused with a
//       message that names the key and the drop-in, writing nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_another_layer_defines_is_neither_copied_nor_changed() {
    let mut f = Fixture::new(OPENAI);
    drop_in(
        &mut f,
        "limits",
        "[providers.api]\nmax_concurrent_requests = 2\n[providers.local]\nmax_concurrent_requests = 2\n",
    )
    .await;
    assert_eq!(limit_of(&f, "api"), Some(2));
    assert_eq!(limit_of(&f, "local"), Some(2));

    // The form of `local` as the snapshot shows it: the limit it sends is the effective one.
    let before = f.file();
    assert_eq!(
        edit(&mut f, "keep", "local", with_limit(Some(2))).await,
        OperationState::Ready
    );
    assert!(
        !f.file().contains("max_concurrent_requests"),
        "{}",
        f.file()
    );
    assert_eq!(limit_of(&f, "local"), Some(2));
    assert!(f.file().contains("[providers.local]"), "{before}");

    for (id, limit) in [("change", Some(9)), ("remove", None)] {
        let before = f.file();
        let state = edit(&mut f, id, "local", with_limit(limit)).await;
        assert!(
            matches!(state, OperationState::Failed { .. }),
            "{id}: {state:?}"
        );
        let message = f.message.clone().unwrap_or_default();
        assert!(
            message.contains("max_concurrent_requests") && message.contains("limits.toml"),
            "{id}: {message}"
        );
        assert_eq!(f.file(), before, "{id}");

        let state = set_limit(&mut f, &format!("{id}-api"), "api", limit).await;
        assert!(
            matches!(state, OperationState::Failed { .. }),
            "{id}: {state:?}"
        );
        let message = f.message.clone().unwrap_or_default();
        assert!(message.contains("limits.toml"), "{id}: {message}");
        assert_eq!(f.file(), before, "{id}");
    }
    assert_eq!(limit_of(&f, "local"), Some(2));
    assert_eq!(limit_of(&f, "api"), Some(2));
}

// Given: a provider that only a drop-in defines
// When: its limit is saved
// Then: it is refused, and the file does not gain a profile
#[tokio::test(flavor = "multi_thread")]
async fn the_limit_of_a_provider_only_a_drop_in_defines_is_refused() {
    let mut f = Fixture::new("version = 3\n");
    drop_in(
        &mut f,
        "only",
        "[providers.api]\ntype = 'openai'\napi_key_env = 'EVORCH_TEST_ABSENT_KEY'\nmodels = ['gpt-5']\ndefault_model = 'gpt-5'\n",
    )
    .await;
    let before = f.file();
    let state = set_limit(&mut f, "drop-in-only", "api", Some(3)).await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert_eq!(f.file(), before);
}

fn renamed_with_limit(name: &str, limit: Option<u32>) -> ProviderInput {
    let mut input = with_limit(limit);
    if let ProviderInput::OpenaiCompatible { name: slot, .. } = &mut input {
        *slot = name.into();
    }
    input
}

// Given: a limit that a drop-in defines under the name `local`
// When: the provider is renamed with the limit the form shows (the effective one, unchanged)
// Then: it is refused naming the key and the drop-in, and nothing is written; a limit that the
//       file itself has goes with the provider to its new name
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_does_not_leave_another_layers_limit_behind() {
    let mut f = Fixture::new(OPENAI);
    drop_in(
        &mut f,
        "limits",
        "[providers.local]\nmax_concurrent_requests = 2\n",
    )
    .await;
    let before = f.file();
    let state = edit(
        &mut f,
        "rename",
        "local",
        renamed_with_limit("moved", Some(2)),
    )
    .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    let message = f.message.clone().unwrap_or_default();
    assert!(
        message.contains("max_concurrent_requests") && message.contains("limits.toml"),
        "{message}"
    );
    assert_eq!(f.file(), before);

    let own = OPENAI.replace(
        "[providers.local]\n",
        "[providers.local]\nmax_concurrent_requests = 5\n",
    );
    let mut f = Fixture::new(&own);
    assert_eq!(limit_of(&f, "local"), Some(5));
    let state = edit(
        &mut f,
        "rename",
        "local",
        renamed_with_limit("moved", Some(5)),
    )
    .await;
    assert_eq!(state, OperationState::Ready);
    assert_eq!(limit_of(&f, "moved"), Some(5));
    assert!(f.snapshot().providers.iter().all(|p| p.name != "local"));
}
