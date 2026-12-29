use config::ReasoningReplay::{Omit, Preserve};
use serde_json::json;

use super::{ReplayMarker, built_in, decide, legacy, mark, sends};
use crate::message::{ContentBlock, Message, Role};

fn marker(model: &str, decision: config::ReasoningReplay) -> ReplayMarker {
    ReplayMarker {
        model: model.into(),
        decision,
    }
}

// Given: the replay table / When: look up model names / Then: only a case-insensitive prefix
// of the last `/` segment matches a row. `legacy` keeps the exact Kimi/Moonshot vectors the table
// had before DeepSeek was added, and DeepSeek is built-in preserve but not legacy.
#[test]
fn table_matches_prefix_of_last_segment_case_insensitively() {
    for model in [
        "kimi-k3",
        "KIMI-K3",
        "moonshot-v1-8k",
        "MoonShot-v1",
        "proxy/nested/kimi-k3",
        "proxy/Moonshot-v1-8k",
    ] {
        assert!(legacy(model), "{model} is legacy");
        assert_eq!(built_in(model), Preserve, "{model}");
    }
    for model in [
        "deepseek-v4-pro",
        "DeepSeek-V4",
        "proxy/deepseek-chat",
        "deepseek",
    ] {
        assert!(!legacy(model), "{model} is not legacy");
        assert_eq!(built_in(model), Preserve, "{model}");
    }
    for model in [
        "gpt-5",
        "",
        "kim",
        "my-kimi",
        "kimi/gpt-5",
        "moonshot/gpt-5",
        "kimi/",
        "proxy/not-kimi",
        "my-deepseek",
        "deep",
        "deepseek/gpt-5",
    ] {
        assert!(!legacy(model), "{model}");
        assert_eq!(built_in(model), Omit, "{model}");
    }
}

// Given: a configured override / When: deciding / Then: it wins over the table in both directions.
#[test]
fn configured_override_takes_precedence_over_the_table() {
    assert_eq!(decide(None, "kimi-k3"), Preserve);
    assert_eq!(decide(None, "gpt-5"), Omit);
    assert_eq!(decide(Some(Omit), "kimi-k3"), Omit);
    assert_eq!(decide(Some(Preserve), "gpt-5"), Preserve);
    assert_eq!(decide(Some(Omit), "deepseek-v4-pro"), Omit);
}

// Given: every cell of the send rule / When: evaluating / Then: the same model keeps its recorded
// decision, and everything else follows the destination's legacy flag only.
#[test]
fn send_rule_truth_table() {
    let kimi = "kimi-k3";
    let deepseek = "deepseek-v4-pro";
    let other = "other-model";
    let cases = [
        // (marker, destination, expected)
        (None, kimi, true),
        (None, deepseek, false),
        (None, other, false),
        (Some(marker(deepseek, Preserve)), deepseek, true),
        (Some(marker(deepseek, Omit)), deepseek, false),
        (Some(marker(other, Preserve)), other, true),
        (Some(marker(other, Omit)), other, false),
        (Some(marker(kimi, Omit)), kimi, false),
        (Some(marker(kimi, Preserve)), kimi, true),
        (Some(marker(deepseek, Preserve)), kimi, true),
        (Some(marker(deepseek, Omit)), kimi, true),
        (Some(marker(deepseek, Preserve)), other, false),
        (Some(marker(other, Preserve)), deepseek, false),
        (Some(marker(other, Preserve)), kimi, true),
    ];
    for (stored, dest, expected) in cases {
        assert_eq!(
            sends(stored.as_ref(), dest, legacy(dest)),
            expected,
            "{stored:?} -> {dest}"
        );
    }
}

// Given: a response message / When: marking / Then: only reasoning without a marker is marked.
#[test]
fn mark_sets_unmarked_reasoning_only() {
    let kept = marker("other-model", Omit);
    let mut message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Reasoning {
                text: "a".into(),
                replay: None,
            },
            ContentBlock::Reasoning {
                text: "b".into(),
                replay: Some(kept.clone()),
            },
            ContentBlock::Text { text: "t".into() },
        ],
    };
    mark(&mut message, "deepseek-v4-pro", Preserve);
    assert_eq!(
        message.content,
        vec![
            ContentBlock::Reasoning {
                text: "a".into(),
                replay: Some(marker("deepseek-v4-pro", Preserve)),
            },
            ContentBlock::Reasoning {
                text: "b".into(),
                replay: Some(kept),
            },
            ContentBlock::Text { text: "t".into() },
        ]
    );
}

// Given: blocks without and with a marker / When: serialized and read back / Then: unmarked
// blocks keep the pre-marker JSON bytes and both forms round-trip.
#[test]
fn serde_round_trips_and_unmarked_json_is_unchanged() {
    let plain = ContentBlock::Reasoning {
        text: "x".into(),
        replay: None,
    };
    assert_eq!(
        serde_json::to_string(&plain).unwrap(),
        r#"{"type":"reasoning","text":"x"}"#
    );
    let marked = ContentBlock::Reasoning {
        text: "x".into(),
        replay: Some(marker("deepseek-v4-pro", Preserve)),
    };
    assert_eq!(
        serde_json::to_value(&marked).unwrap(),
        json!({"type":"reasoning","text":"x","replay":{"model":"deepseek-v4-pro","decision":"preserve"}})
    );
    for block in [plain, marked] {
        let text = serde_json::to_string(&block).unwrap();
        assert_eq!(serde_json::from_str::<ContentBlock>(&text).unwrap(), block);
    }
    let omit = ContentBlock::Reasoning {
        text: "x".into(),
        replay: Some(marker("m", Omit)),
    };
    let text = serde_json::to_string(&omit).unwrap();
    assert!(text.contains(r#""decision":"omit""#), "{text}");
    assert_eq!(serde_json::from_str::<ContentBlock>(&text).unwrap(), omit);
}

// Given: records saved before the marker existed / When: decoded / Then: the missing key is None.
#[test]
fn missing_key_decodes_as_unmarked() {
    let block: ContentBlock =
        serde_json::from_str(r#"{"type":"reasoning","text":"legacy"}"#).unwrap();
    assert_eq!(
        block,
        ContentBlock::Reasoning {
            text: "legacy".into(),
            replay: None
        }
    );
}

// Given: every malformed marker shape / When: decoded through the tagged `ContentBlock` (the
// buffered path derive uses) / Then: each is an error, including the two shapes derive would
// accept: a sequence and a single-key map for the decision.
#[test]
fn malformed_markers_are_rejected_through_content_block() {
    let bad = [
        "null",
        r#""bogus""#,
        r#""excluded""#,
        "7",
        "true",
        r#"["deepseek-v4-pro","preserve"]"#,
        r#"{"model":"deepseek-v4-pro","decision":{"preserve":null}}"#,
        r#"{"model":"deepseek-v4-pro","decision":"keep"}"#,
        r#"{"model":"deepseek-v4-pro","decision":null}"#,
        r#"{"decision":"preserve"}"#,
        r#"{"model":"deepseek-v4-pro"}"#,
        "{}",
        r#"{"model":"deepseek-v4-pro","decision":"preserve","extra":1}"#,
        r#"{"model":7,"decision":"preserve"}"#,
        r#"{"model":"a","model":"a","decision":"preserve"}"#,
        r#"{"model":"a","decision":"preserve","decision":"omit"}"#,
    ];
    for replay in bad {
        let text = format!(r#"{{"type":"reasoning","text":"x","replay":{replay}}}"#);
        assert!(
            serde_json::from_str::<ContentBlock>(&text).is_err(),
            "{replay} must be rejected"
        );
        let in_message = format!(r#"{{"role":"assistant","content":[{text}]}}"#);
        assert!(
            serde_json::from_str::<Message>(&in_message).is_err(),
            "{replay} must be rejected inside a message"
        );
    }
}

// Frozen copy of the replay rules as they were before the capability table (#1992). It names
// its own literals on purpose.
fn legacy_row(model: &str) -> Option<bool> {
    let name = model.rsplit('/').next().unwrap_or_default();
    [("kimi", true), ("moonshot", true), ("deepseek", false)]
        .into_iter()
        .find(|(prefix, _)| {
            name.get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        })
        .map(|(_, legacy)| legacy)
}

fn legacy_built_in(model: &str) -> config::ReasoningReplay {
    if legacy_row(model).is_some() {
        Preserve
    } else {
        Omit
    }
}

fn legacy_legacy(model: &str) -> bool {
    legacy_row(model).is_some_and(|legacy| legacy)
}

fn legacy_decide(
    configured: Option<config::ReasoningReplay>,
    model: &str,
) -> config::ReasoningReplay {
    configured.unwrap_or_else(|| legacy_built_in(model))
}

#[test]
fn replay_decisions_are_those_of_the_frozen_rules() {
    for model in crate::model_id_corpus::model_ids() {
        assert_eq!(built_in(model), legacy_built_in(model), "{model:?}");
        assert_eq!(legacy(model), legacy_legacy(model), "{model:?}");
        for configured in [None, Some(Preserve), Some(Omit)] {
            assert_eq!(
                decide(configured, model),
                legacy_decide(configured, model),
                "{model:?} {configured:?}"
            );
        }
    }
}
