//! Explicit model ID corpus of the capability parity tests (issue #1992).
//!
//! Included with `#[path]` by every crate that compares a capability decision with a frozen
//! copy of the previous rule. The includer names `config::types::provider` as
//! `corpus_defaults` next to the module declaration.

use super::corpus_defaults::{
    CLAUDE_DEFAULT_MODEL, CLAUDE_DEFAULT_MODELS, CODEX_DEFAULT_MODEL, CODEX_DEFAULT_MODELS,
    CURSOR_DEFAULT_MODEL, CURSOR_DEFAULT_MODELS, KIMI_DEFAULT_MODEL, KIMI_DEFAULT_MODELS,
    NEURALWATT_DEFAULT_MODEL, OPENAI_DEFAULT_MODEL, OPENAI_DEFAULT_MODELS,
    OPENCODE_GO_DEFAULT_MODEL, OPENROUTER_DEFAULT_MODEL,
};

const LISTED: &[&str] = &[
    // The catalog fixture and the catalogs of the image input tests.
    "gpt-4o",
    "gpt-4o-mini",
    "gpt-4o-text",
    "gpt-4o-empty",
    "gpt-4o-nomod",
    "unregistered-model",
    "vision-model",
    "text-model",
    "unlisted-modalities",
    "unknown-model",
    // Existing configuration tests of the model kind.
    "gpt-5",
    "gpt-image-1",
    "custom-draw",
    "gpt-image-preview",
    "gpt-image-1-mini",
    "gpt-image-2.5-preview",
    "GPT-Image-2",
    "chatgpt-image-latest",
    "dall-e-3",
    "DALL-E-2",
    " gpt-image-1 ",
    "gpt-image",
    "gpt-4o-image",
    "gpt-5-image-mini",
    "openai/gpt-image-1",
    "chatgpt-4o-latest",
    "dall-e",
    "gpt-6-astra",
    "画像",
    "house-painter",
    "unlisted",
    "gpt-image-2",
    // The existing reasoning replay profile test.
    "deepseek-v4-pro",
    "other-model",
    "kimi-k3",
    // One input per built-in rule.
    "moonshot-v1",
    "gpt-6.3-astra",
    // Boundaries: case, surrounding space, provider prefixes, bare prefixes, empty segments.
    "",
    "/",
    "GPT-IMAGE-1",
    " dall-e-3",
    "gpt-image-",
    "gpt-imagex",
    "image-gpt",
    "KIMI-K3",
    "MoonShot-v1-8k",
    " kimi-k3",
    "kimi-k3 ",
    "kimi",
    "kim",
    "kimi/",
    "kimi/gpt-5",
    "moonshot/gpt-5",
    "my-kimi",
    "provider/kimi-k3",
    "proxy/nested/Moonshot-v1",
    "a/b/DeepSeek-x",
    "DeepSeek-V4",
    "deepseek",
    "deep",
    "deepseek/gpt-5",
    "my-deepseek",
    "GPT-6.3-astra",
    "gpt-6.3-astra ",
    " gpt-6.3-astra",
    "openai/gpt-6.3-astra",
    "gpt-6.3-astra-mini",
    "gpt-6.3",
    "foo",
];

/// The listed IDs and every default model constant.
pub(crate) fn model_ids() -> Vec<&'static str> {
    let mut ids = LISTED.to_vec();
    for models in [
        CODEX_DEFAULT_MODELS,
        OPENAI_DEFAULT_MODELS,
        KIMI_DEFAULT_MODELS,
        CLAUDE_DEFAULT_MODELS,
        CURSOR_DEFAULT_MODELS,
    ] {
        ids.extend_from_slice(models);
    }
    ids.extend([
        CODEX_DEFAULT_MODEL,
        OPENAI_DEFAULT_MODEL,
        KIMI_DEFAULT_MODEL,
        CLAUDE_DEFAULT_MODEL,
        CURSOR_DEFAULT_MODEL,
        OPENCODE_GO_DEFAULT_MODEL,
        NEURALWATT_DEFAULT_MODEL,
        OPENROUTER_DEFAULT_MODEL,
    ]);
    ids.sort_unstable();
    ids.dedup();
    ids
}
