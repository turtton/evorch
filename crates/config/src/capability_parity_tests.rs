//! The model kind decisions stay those of a frozen copy of the rules that preceded the
//! capability table (issue #1992). The copy names its own literals on purpose.

use crate::types::provider as corpus_defaults;
use crate::{ModelEntryConfig, ModelKind};

#[path = "../shared-test-support/model_id_corpus.rs"]
mod model_id_corpus;

fn legacy_infer(model_id: &str) -> ModelKind {
    let id = model_id.trim();
    let image = ["gpt-image-", "chatgpt-image-", "dall-e-"]
        .iter()
        .any(|prefix| {
            id.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        });
    if image {
        ModelKind::ImageGeneration
    } else {
        ModelKind::Chat
    }
}

fn legacy_effective_kind(entry: &ModelEntryConfig) -> ModelKind {
    entry.kind.unwrap_or_else(|| legacy_infer(&entry.id))
}

#[test]
fn model_kinds_resolve_as_the_frozen_rules_did() {
    for id in model_id_corpus::model_ids() {
        assert_eq!(ModelKind::infer(id), legacy_infer(id), "{id:?}");
        for kind in [
            None,
            Some(ModelKind::Chat),
            Some(ModelKind::ImageGeneration),
        ] {
            let entry = ModelEntryConfig {
                kind,
                ..ModelEntryConfig::enabled(id)
            };
            assert_eq!(
                entry.effective_kind(),
                legacy_effective_kind(&entry),
                "{id:?} {kind:?}"
            );
        }
    }
}
