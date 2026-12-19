use config::{ApiProtocolConfig, ModelEntryConfig, ProviderTypeConfig, SubscriptionProviderInput};

#[test]
fn provider_types_choose_their_native_protocol_and_preserve_secret_free_references() {
    for (kind, protocol) in [
        ("cursor", ApiProtocolConfig::CursorAgent),
        (
            "anthropic-subscription",
            ApiProtocolConfig::AnthropicMessages,
        ),
        ("anthropic", ApiProtocolConfig::AnthropicMessages),
    ] {
        let text = format!(
            "type = '{kind}'\ncredential = {{ type = 'keyring', service = 'evorch', account = 'account' }}"
        );
        let profile: config::ProviderProfileConfig = toml::from_str(&text).unwrap();
        assert_eq!(profile.api_protocol, protocol);
        assert!(!profile.models.is_empty());
        assert!(profile.models.iter().any(|m| m.id == profile.default_model));
        assert!(
            toml::from_str::<config::ProviderProfileConfig>(&format!(
                "{text}\naccess_token='secret'"
            ))
            .is_err()
        );
    }
}

#[test]
fn subscription_save_renames_atomically_and_rejects_invalid_input_without_touching_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    let mut input = SubscriptionProviderInput {
        name: "claude".into(),
        provider_type: ProviderTypeConfig::AnthropicSubscription,
        account: "claude-account".into(),
        base_url: "https://api.anthropic.com/v1".into(),
        models: vec![ModelEntryConfig::enabled("claude-sonnet-4-6")],
        excluded_models: vec!["claude-opus-4-6".into()],
        default_model: "claude-sonnet-4-6".into(),
    };
    config::save_subscription_provider_edit(&path, &input, None).unwrap();
    input.name = "claude-work".into();
    config::save_subscription_provider_edit(&path, &input, Some("claude")).unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    let value: toml::Value = toml::from_str(&saved).unwrap();
    assert!(value["providers"].get("claude").is_none());
    assert_eq!(
        value["providers"]["claude-work"]["credential"]["account"].as_str(),
        Some("claude-account")
    );
    assert_eq!(
        value["providers"]["claude-work"]["excluded_models"][0].as_str(),
        Some("claude-opus-4-6")
    );
    input.default_model = "missing".into();
    assert!(config::save_subscription_provider_edit(&path, &input, Some("claude-work")).is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), saved);
}

// Given: a subscription profile whose `backend` and `sdk_live` were written by hand
// When: the settings form saves it again, and then renames it
// Then: both keys survive each save (the form does not know them), so an unrelated save never
//       drops an explicit backend or the material that ends the runs already on the SDK
#[test]
fn a_subscription_save_keeps_the_backend_and_the_sdk_live_material_written_by_hand() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    let mut input = SubscriptionProviderInput {
        name: "claude".into(),
        provider_type: ProviderTypeConfig::AnthropicSubscription,
        account: "claude-account".into(),
        base_url: "https://api.anthropic.com/v1".into(),
        models: vec![ModelEntryConfig::enabled("claude-sonnet-4-6")],
        excluded_models: vec![],
        default_model: "claude-sonnet-4-6".into(),
    };
    config::save_subscription_provider_edit(&path, &input, None).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let by_hand = "[providers.claude]\nbackend = { type = \"agent-sdk\", max_resident_sessions = 3 }\nsdk_live = { bundle = \"/nix/store/x-bridge\", store = \"/var/lib/evorch/claude-profile\", expected_account = \"acct-00000000000000000000000000000000\" }";
    std::fs::write(&path, text.replace("[providers.claude]", by_hand)).unwrap();

    config::save_subscription_provider_edit(&path, &input, Some("claude")).unwrap();
    input.name = "claude-work".into();
    config::save_subscription_provider_edit(&path, &input, Some("claude")).unwrap();

    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let kept = &saved["providers"]["claude-work"];
    assert_eq!(kept["backend"]["type"].as_str(), Some("agent-sdk"));
    assert_eq!(
        kept["sdk_live"]["store"].as_str(),
        Some("/var/lib/evorch/claude-profile")
    );
    assert!(saved["providers"].get("claude").is_none());
}
