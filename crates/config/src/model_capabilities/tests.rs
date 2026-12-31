use super::Capability::{ImageGeneration, ImageInput, NativeVideoRead, ReasoningReplay as Replay};
use super::Source::{BuiltIn, Config, ModelsDev};
use super::Support::{Supported, Unknown, Unsupported};
use super::*;
use crate::ModelEntryConfig;

const fn decided(support: Support, source: Source) -> Resolved {
    Resolved {
        support,
        source: Some(source),
    }
}

const UNKNOWN: Resolved = Resolved {
    support: Unknown,
    source: None,
};

/// Every models.dev answer a caller can hand in, and none at all.
const FACTS: [Option<ModelsDevFacts>; 4] = [
    None,
    Some(ModelsDevFacts { image_input: None }),
    Some(ModelsDevFacts {
        image_input: Some(false),
    }),
    Some(ModelsDevFacts {
        image_input: Some(true),
    }),
];

fn built_in_only(capability: Capability, model_id: &str) -> Resolved {
    resolve(capability, model_id, None, &Overrides::default())
}

#[test]
fn the_last_layer_that_knows_wins_in_built_in_models_dev_config_order() {
    let layers = [None, Some(Unsupported), Some(Supported)];
    for built_in in layers {
        for models_dev in layers {
            for config in layers {
                let expected = match (built_in, models_dev, config) {
                    (_, _, Some(support)) => decided(support, Config),
                    (_, Some(support), None) => decided(support, ModelsDev),
                    (Some(support), None, None) => decided(support, BuiltIn),
                    (None, None, None) => UNKNOWN,
                };
                assert_eq!(
                    combine(built_in, models_dev, config),
                    expected,
                    "{built_in:?} {models_dev:?} {config:?}"
                );
            }
        }
    }
}

#[test]
fn image_generation_comes_from_the_prefixes_and_the_written_kind_only() {
    for id in ["gpt-image-1", "DALL-E-3", "  chatgpt-image-x"] {
        for facts in FACTS {
            assert_eq!(
                resolve(ImageGeneration, id, facts.as_ref(), &Overrides::default()),
                decided(Supported, BuiltIn),
                "{id:?} {facts:?}"
            );
        }
    }
    let written = |kind| Overrides {
        kind: Some(kind),
        ..Overrides::default()
    };
    assert_eq!(
        resolve(
            ImageGeneration,
            "gpt-image-1",
            None,
            &written(ModelKind::Chat)
        ),
        decided(Unsupported, Config)
    );
    assert_eq!(
        resolve(
            ImageGeneration,
            "my-painter",
            None,
            &written(ModelKind::ImageGeneration)
        ),
        decided(Supported, Config)
    );
    for facts in FACTS {
        assert_eq!(
            resolve(
                ImageGeneration,
                "gpt-4o",
                facts.as_ref(),
                &Overrides::default()
            ),
            UNKNOWN,
            "{facts:?}"
        );
    }
}

#[test]
fn the_effective_kind_is_the_written_kind_else_the_built_in_one() {
    for (id, written, expected) in [
        ("gpt-image-1", Some(ModelKind::Chat), ModelKind::Chat),
        (
            "custom-draw",
            Some(ModelKind::ImageGeneration),
            ModelKind::ImageGeneration,
        ),
        (
            "house-painter",
            Some(ModelKind::ImageGeneration),
            ModelKind::ImageGeneration,
        ),
        ("gpt-5", None, ModelKind::Chat),
        ("gpt-image-1", None, ModelKind::ImageGeneration),
        ("dall-e-3", None, ModelKind::ImageGeneration),
    ] {
        let entry = ModelEntryConfig {
            kind: written,
            ..ModelEntryConfig::enabled(id)
        };
        assert_eq!(entry.effective_kind(), expected, "{id:?} {written:?}");
    }
}

#[test]
fn reasoning_replay_comes_from_the_built_in_rows_and_the_setting() {
    let written = |replay| Overrides {
        reasoning_replay: Some(replay),
        ..Overrides::default()
    };
    for id in ["kimi-k3", "provider/DeepSeek-v4"] {
        assert_eq!(built_in_only(Replay, id), decided(Supported, BuiltIn));
        assert_eq!(
            resolve(Replay, id, None, &written(ReasoningReplay::Omit)),
            decided(Unsupported, Config)
        );
    }
    assert_eq!(built_in_only(Replay, "gpt-4o"), UNKNOWN);
    assert_eq!(
        resolve(Replay, "gpt-4o", None, &written(ReasoningReplay::Preserve)),
        decided(Supported, Config)
    );
    assert!(reasoning_replay_legacy("kimi-k3"));
    assert!(reasoning_replay_legacy("proxy/Moonshot-v1"));
    assert!(!reasoning_replay_legacy("deepseek-v4-pro"));
    assert!(!reasoning_replay_legacy("gpt-4o"));
}

#[test]
fn image_input_comes_from_the_setting_then_models_dev() {
    let listed = |image_input| ModelsDevFacts {
        image_input: Some(image_input),
    };
    assert_eq!(
        resolve(
            ImageInput,
            "any",
            Some(&listed(true)),
            &Overrides::default()
        ),
        decided(Supported, ModelsDev)
    );
    assert_eq!(
        resolve(
            ImageInput,
            "any",
            Some(&listed(false)),
            &Overrides::default()
        ),
        decided(Unsupported, ModelsDev)
    );
    assert_eq!(
        resolve(
            ImageInput,
            "any",
            Some(&ModelsDevFacts::default()),
            &Overrides::default()
        ),
        UNKNOWN
    );
    assert_eq!(built_in_only(ImageInput, "any"), UNKNOWN);

    let written = |image_input| Overrides {
        image_input: Some(image_input),
        ..Overrides::default()
    };
    for (setting, facts, expected) in [
        (true, Some(listed(false)), Supported),
        (false, Some(listed(true)), Unsupported),
        (true, None, Supported),
    ] {
        assert_eq!(
            resolve(ImageInput, "any", facts.as_ref(), &written(setting)),
            decided(expected, Config),
            "{setting} {facts:?}"
        );
    }
}

#[test]
fn native_video_reading_needs_the_exact_wire_model_id() {
    for facts in FACTS {
        assert_eq!(
            resolve(
                NativeVideoRead,
                "gpt-6.3-astra",
                facts.as_ref(),
                &Overrides::default()
            ),
            decided(Supported, BuiltIn),
            "{facts:?}"
        );
    }
    for id in [
        "GPT-6.3-astra",
        "gpt-6.3-astra ",
        " gpt-6.3-astra",
        "openai/gpt-6.3-astra",
        "gpt-6.3-astra-mini",
        "gpt-6.3",
    ] {
        for facts in FACTS {
            assert_eq!(
                resolve(NativeVideoRead, id, facts.as_ref(), &Overrides::default()),
                UNKNOWN,
                "{id:?} {facts:?}"
            );
        }
    }
}

#[test]
fn a_model_no_layer_knows_is_unknown_for_every_capability() {
    for id in ["foo", ""] {
        for capability in [ImageGeneration, Replay, ImageInput, NativeVideoRead] {
            assert_eq!(
                built_in_only(capability, id),
                UNKNOWN,
                "{id:?} {capability:?}"
            );
        }
    }
}
