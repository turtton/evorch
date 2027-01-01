//! What a request carries for a tool-result image, decided by the models.dev metadata of the
//! model it is sent to (issue #1992).

use providers::ToolResultContent;

use super::*;

const CATALOG: &str = include_str!("image_input_catalog.json");

/// Listed with image input, listed without it, listed with an empty list, listed without
/// modalities, and absent from the catalog.
const MODELS: [&str; 5] = [
    "gpt-4o",
    "gpt-4o-text",
    "gpt-4o-empty",
    "gpt-4o-nomod",
    "unregistered-model",
];

const OMITTED: &str =
    "[Image omitted: the current model cannot view images. It is saved at /w/shot.png.]";

pub(super) fn models_dev_cache() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let api: serde_json::Value = serde_json::from_str(CATALOG).unwrap();
    let data = serde_json::json!({"fetched_at": now, "api": api});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    dir
}

/// The messages the provider of `model_id` receives for `history`, without system messages.
async fn sent(cache: &tempfile::TempDir, model_id: &str, history: &[Message]) -> Vec<Message> {
    sent_with_setting(cache, model_id, None, history).await
}

/// [`sent`], with `image_input` written on the entry of `model_id`.
async fn sent_with_setting(
    cache: &tempfile::TempDir,
    model_id: &str,
    image_input: Option<bool>,
    history: &[Message],
) -> Vec<Message> {
    let (mut model, requests) = routed_model(Ok(response()), model_id, None);
    model.provider_configs = BTreeMap::from([(
        "local".to_owned(),
        config::ProviderProfileConfig {
            provider_type: config::ProviderTypeConfig::OpenAi,
            models: MODELS
                .into_iter()
                .map(|id| config::ModelEntryConfig {
                    image_input: image_input.filter(|_| id == model_id),
                    ..config::ModelEntryConfig::enabled(id)
                })
                .collect(),
            ..Default::default()
        },
    )]);
    model.metadata_catalog_dir = Some(cache.path().to_owned());

    model
        .complete(
            &AgentInvocationContext {
                run_id: "run".into(),
                ..Default::default()
            },
            Role::Worker,
            history,
            &[],
        )
        .await
        .unwrap();

    let requests = requests.lock().unwrap();
    let [request] = requests.as_slice() else {
        panic!("expected one request, got {}", requests.len());
    };
    assert_eq!(request.model, model_id);
    request
        .messages
        .iter()
        .filter(|message| message.role != MessageRole::System)
        .cloned()
        .collect()
}

fn text(text: &str) -> ToolResultContent {
    ToolResultContent::Text { text: text.into() }
}

fn image() -> ToolResultContent {
    ToolResultContent::Image {
        media_type: "image/png".into(),
        data: "AAAA".into(),
        source: Some("/w/shot.png".into()),
    }
}

fn history(second_part: ToolResultContent) -> Vec<Message> {
    vec![
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "look".into(),
            }],
        },
        Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call".into(),
                name: "read".into(),
                input: serde_json::json!({"path": "/w/shot.png"}),
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "call".into(),
                content: vec![text("Image /w/shot.png"), second_part],
                is_error: false,
            }],
        },
    ]
}

#[tokio::test]
async fn only_a_model_listed_without_image_input_gets_a_note_instead_of_the_image() {
    let cache = models_dev_cache();
    let with_image = history(image());

    for model_id in MODELS {
        let expected = if model_id == "gpt-4o-text" {
            history(text(OMITTED))
        } else {
            with_image.clone()
        };

        assert_eq!(
            sent(&cache, model_id, &with_image).await,
            expected,
            "{model_id}"
        );
    }
}

#[tokio::test]
async fn the_image_input_setting_does_not_change_what_is_sent() {
    let cache = models_dev_cache();
    let with_image = history(image());

    assert_eq!(
        sent_with_setting(&cache, "gpt-4o", Some(false), &with_image).await,
        with_image
    );
    assert_eq!(
        sent_with_setting(&cache, "gpt-4o-text", Some(true), &with_image).await,
        history(text(OMITTED))
    );
}

#[tokio::test]
async fn a_history_without_images_is_sent_unchanged_to_every_model() {
    let cache = models_dev_cache();
    let without_image = history(text("no image"));

    for model_id in MODELS {
        assert_eq!(
            sent(&cache, model_id, &without_image).await,
            without_image,
            "{model_id}"
        );
    }
}
