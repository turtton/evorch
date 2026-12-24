use super::*;

#[test]
fn model_effort_levels_match_accepted_reasoning_controls() {
    let manual = &["none", "low", "medium", "high"][..];
    let adaptive = &["none", "low", "medium", "high", "max"][..];
    let adaptive_xhigh = &["none", "low", "medium", "high", "xhigh", "max"][..];
    let required = &["low", "medium", "high", "max"][..];
    let required_xhigh = &["low", "medium", "high", "xhigh", "max"][..];
    for (model, expected) in [
        ("claude-3-7-sonnet-20250219", manual),
        ("claude-sonnet-4-5", manual),
        ("claude-opus-4-5-20251101", manual),
        ("claude-sonnet-4-6", adaptive),
        ("claude-opus-4-7-20261017", adaptive_xhigh),
        ("claude-mythos-preview", required),
        ("claude-sonnet-5-5", required_xhigh),
        ("claude-fable-5-1-20261017", required_xhigh),
        ("claude-fable-5-2", required_xhigh),
        ("claude-fable-5-2-20261017", required_xhigh),
        ("claude-mythos-5-2-20261017", required_xhigh),
        ("claude-fable-5-2-custom", &[][..]),
        ("claude-fable-5-20", &[][..]),
        ("claude-opus-4-7-custom", &[][..]),
        ("claude-opus-4-70", &[][..]),
        ("unknown", &[][..]),
    ] {
        assert_eq!(effort_levels(model), expected, "{model}");
        for effort in [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "custom",
        ] {
            assert_eq!(
                ClaudeWireProfile
                    .reasoning(model, 32768, Some(effort))
                    .is_ok(),
                expected.contains(&effort),
                "{model}: {effort}"
            );
        }
        assert_eq!(
            ClaudeWireProfile.reasoning(model, 0, None).unwrap(),
            ClaudeReasoningControls::default(),
            "{model}"
        );
    }
}

#[test]
fn adaptive_models_emit_effort_and_preserve_thinking_across_tool_turns() {
    let profile = ClaudeWireProfile;
    for model in ["claude-sonnet-4-6", "claude-opus-4-6", "claude-opus-4-7"] {
        for effort in ["low", "medium", "high", "max"] {
            let controls = profile.reasoning(model, 8192, Some(effort)).unwrap();
            assert_eq!(
                controls.thinking,
                Some(json!({"type":"adaptive","display":"summarized"}))
            );
            assert_eq!(controls.output_config, Some(json!({"effort": effort})));
            assert_eq!(
                controls.context_management,
                Some(json!({"edits":[{"type":"clear_thinking_20251015","keep":"all"}]}))
            );
            assert!(controls.is_enabled());
        }
    }
    assert!(
        profile
            .reasoning("claude-opus-4-7", 8192, Some("xhigh"))
            .is_ok()
    );
    for model in ["claude-sonnet-4-6", "claude-opus-4-6"] {
        assert!(profile.reasoning(model, 8192, Some("xhigh")).is_err());
    }
}

#[test]
fn manual_thinking_budgets_are_bounded_and_effort_is_only_sent_where_supported() {
    let profile = ClaudeWireProfile;
    for model in [
        "claude-3-7-sonnet-20250219",
        "claude-sonnet-4-20250514",
        "claude-opus-4-0",
        "claude-opus-4-1-20250805",
        "claude-sonnet-4-5",
        "claude-haiku-4-5",
        "claude-opus-4-5-20251101",
    ] {
        for (effort, budget) in [("low", 1024), ("medium", 4096), ("high", 16384)] {
            for max_tokens in [1025, 8192, 32768] {
                let controls = profile.reasoning(model, max_tokens, Some(effort)).unwrap();
                assert_eq!(
                    controls.thinking,
                    Some(json!({"type":"enabled","budget_tokens":budget.min(max_tokens-1)}))
                );
                assert_eq!(
                    controls.output_config.is_some(),
                    model.starts_with("claude-opus-4-5")
                );
                assert_eq!(
                    controls.context_management.is_some(),
                    !model.starts_with("claude-3-7")
                );
            }
        }
        assert!(profile.reasoning(model, 1024, Some("low")).is_err());
        assert!(profile.reasoning(model, 0, Some("high")).is_err());
        assert!(profile.reasoning(model, 8192, Some("max")).is_err());
    }
}

#[test]
fn unspecified_thinking_and_explicit_disable_have_distinct_wire_contracts() {
    let profile = ClaudeWireProfile;
    assert_eq!(
        serde_json::to_value(profile.reasoning("unknown", 0, None).unwrap()).unwrap(),
        json!({})
    );
    for model in ["claude-opus-4-7", "claude-sonnet-4-6", "claude-sonnet-4-5"] {
        let controls = profile.reasoning(model, 8192, Some("none")).unwrap();
        assert_eq!(
            serde_json::to_value(&controls).unwrap(),
            json!({"thinking":{"type":"disabled"}})
        );
        assert!(!controls.is_enabled());
    }
    for model in [
        "claude-opus-4-9",
        "claude-opus-4-70",
        "claude-opus-4-7-custom",
        "unknown",
    ] {
        assert!(profile.reasoning(model, 8192, Some("none")).is_err());
        assert!(profile.reasoning(model, 8192, Some("high")).is_err());
    }
    assert!(
        profile
            .reasoning("claude-opus-4-7", 8192, Some("very-high"))
            .is_err()
    );
}

#[test]
fn current_adaptive_models_validate_effort_and_reject_impossible_disable() {
    let profile = ClaudeWireProfile;
    for (model, can_disable) in [
        ("claude-opus-4-8", true),
        ("claude-opus-5", true),
        ("claude-sonnet-5", true),
        ("claude-haiku-5-5", true),
        ("claude-opus-5-5", false),
        ("claude-sonnet-5-5", false),
        ("claude-fable-5", false),
        ("claude-fable-5-1", false),
        ("claude-fable-5-2", false),
        ("claude-mythos-5", false),
        ("claude-mythos-5-1", false),
        ("claude-mythos-5-2", false),
    ] {
        for effort in ["low", "medium", "high", "xhigh", "max"] {
            let controls = profile.reasoning(model, 8192, Some(effort)).unwrap();
            assert_eq!(controls.output_config, Some(json!({"effort": effort})));
            assert!(controls.is_enabled());
        }
        assert_eq!(
            profile.reasoning(model, 8192, Some("none")).is_ok(),
            can_disable
        );
        assert_eq!(
            serde_json::to_value(profile.reasoning(model, 8192, None).unwrap()).unwrap(),
            json!({})
        );
    }
    assert!(
        profile
            .reasoning("claude-mythos-preview", 8192, Some("max"))
            .is_ok()
    );
    assert!(
        profile
            .reasoning("claude-mythos-preview", 8192, Some("xhigh"))
            .is_err()
    );
    assert!(
        profile
            .reasoning("claude-mythos-preview", 8192, Some("none"))
            .is_err()
    );
}

// Given: API-key requests with and without an explicit effort
// When: controls are resolved per model capability
// Then: supported efforts reuse the subscription mapping minus the Claude Code beta
// `context_management`, while anything unsupported or unspecified sends nothing.
#[test]
fn api_key_reasoning_maps_supported_efforts_and_omits_everything_else() {
    let none = ClaudeReasoningControls::default();
    assert_eq!(
        ClaudeWireProfile.api_key_reasoning("claude-sonnet-4-6", 4096, None),
        none,
        "an unspecified effort must keep the model default"
    );

    let adaptive = ClaudeWireProfile.api_key_reasoning("claude-sonnet-4-6", 4096, Some("high"));
    assert_eq!(
        adaptive.thinking,
        Some(json!({"type": "adaptive", "display": "summarized"}))
    );
    assert_eq!(adaptive.output_config, Some(json!({"effort": "high"})));
    assert_eq!(adaptive.context_management, None);

    let manual = ClaudeWireProfile.api_key_reasoning("claude-sonnet-4-5", 4096, Some("medium"));
    assert_eq!(
        manual.thinking,
        Some(json!({"type": "enabled", "budget_tokens": 4095}))
    );
    assert_eq!(
        manual.output_config, None,
        "effort is unsupported on this model"
    );
    assert_eq!(manual.context_management, None);

    let disabled = ClaudeWireProfile.api_key_reasoning("claude-sonnet-4-6", 4096, Some("none"));
    assert_eq!(disabled.thinking, Some(json!({"type": "disabled"})));
    assert_eq!(disabled.output_config, None);

    for (model, max_tokens, effort) in [
        ("some-gateway/model", 4096, "high"),
        ("claude-sonnet-4-6", 4096, "xhigh"),
        ("claude-sonnet-4-6", 4096, "minimal"),
        ("claude-mythos-preview", 4096, "none"),
        ("claude-sonnet-4-5", 1024, "low"),
        // The Claude Agent SDK backend offers these two (its own table in `claude_agent_sdk::limits`);
        // this shared profile does not know them, so the API-key wire stays what it was.
        ("claude-sonnet-5-6", 64_000, "high"),
        ("claude-opus-5-6", 64_000, "xhigh"),
    ] {
        assert_eq!(
            ClaudeWireProfile.api_key_reasoning(model, max_tokens, Some(effort)),
            none,
            "{model} {effort} must not be sent"
        );
    }
    for model in ["claude-sonnet-5-6", "claude-opus-5-6"] {
        assert!(!ClaudeWireProfile.always_thinks(model), "{model}");
        assert!(effort_levels(model).is_empty(), "{model}");
    }
}
