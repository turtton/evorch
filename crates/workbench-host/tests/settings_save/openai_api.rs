//! Saving an OpenAI API (`type = "openai"`) profile: what the form owns is written, what it
//! does not own stays, and a profile of another type is never edited in place.
use super::*;

const HANDWRITTEN: &str = "version = 3\n\
# my own note about the file\n\
[providers.oa]\n\
type = 'openai' # explicit on purpose\n\
base_url = 'https://proxy.example.invalid/v1'\n\
api_key_env = 'MY_OPENAI_KEY'\n\
api_protocol = 'openai-completions' # not the Responses default\n\
edit_tool = 'apply-patch'\n\
models = ['gpt-a', 'gpt-b']\n\
default_model = 'gpt-a'\n";

fn openai(models: &[&str]) -> ProviderInput {
    ProviderInput::Openai {
        name: "oa".into(),
        base_url: "https://proxy.example.invalid/v1".into(),
        credential: CredentialRef::Env {
            var: "MY_OPENAI_KEY".into(),
        },
        models: models.iter().map(|id| model(id, true)).collect(),
        excluded_models: vec![],
        default_model: models[0].into(),
        max_concurrent_requests: None,
    }
}

// Given: a hand-written OpenAI profile with a proxy URL, an environment key, an explicit protocol
//        and comments
// When: only its models are changed and saved
// Then: the base URL, the credential reference, the protocol, the tool, the comments and the
//       type spelling stay as written
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_of_an_openai_profile_keeps_what_the_form_does_not_own() {
    let mut f = Fixture::new(HANDWRITTEN);
    let expected = f.snapshot().revision;
    let state = f
        .finish(
            "edit",
            SettingsCommand::SaveProvider(Box::new(SaveProvider {
                sign_in: None,
                api_key: None,
                operation_id: op("edit"),
                expected_revision: expected,
                original_name: Some("oa".into()),
                provider: openai(&["gpt-a", "gpt-b", "gpt-c"]),
                management_key: None,
            })),
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{:?}", f.message);
    let file = f.file();
    for kept in [
        "# my own note about the file",
        "type = 'openai' # explicit on purpose",
        "base_url = 'https://proxy.example.invalid/v1'",
        "api_key_env = 'MY_OPENAI_KEY'",
        "api_protocol = 'openai-completions' # not the Responses default",
        "edit_tool = 'apply-patch'",
    ] {
        assert!(file.contains(kept), "{kept}\n{file}");
    }
    assert!(file.contains("gpt-c"), "{file}");
}
