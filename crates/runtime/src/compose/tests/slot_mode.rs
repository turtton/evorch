//! Whether a profile's request slots are handed out in arrival order follows the applied
//! configuration alone. Composing a model over a configuration that disagrees changes nothing.

use super::setup_required::fixture;
use crate::ProviderCapacity;

fn applied(sdk_capable: &str, plain: &str) -> config::Config {
    let mut config = config::Config::default();
    for (name, subscription) in [(sdk_capable, true), (plain, false)] {
        let (provider_type, api_protocol) = if subscription {
            (
                config::ProviderTypeConfig::AnthropicSubscription,
                config::ApiProtocolConfig::AnthropicMessages,
            )
        } else {
            (
                config::ProviderTypeConfig::OpenAi,
                config::ApiProtocolConfig::OpenAiResponses,
            )
        };
        config.providers.insert(
            name.into(),
            config::ProviderProfileConfig {
                provider_type,
                api_protocol,
                max_concurrent_requests: std::num::NonZeroU32::new(1),
                ..Default::default()
            },
        );
    }
    config
}

// Given: an applied configuration in which profile-0 is SDK-capable and profile-1 is not,
//        and a composed model in which it is the other way round (profile-1 has both clients)
// When: the model is composed over the shared registry
// Then: the registry's mode of each profile is still the applied one, in both directions
#[test]
fn composing_a_model_does_not_change_how_a_profile_hands_out_its_slots() {
    let capacity = ProviderCapacity::from_config(&applied("profile-0", "profile-1"));
    assert!(capacity.serves_in_order("profile-0"));
    assert!(!capacity.serves_in_order("profile-1"));
    let _model = fixture(1, true, Some(&capacity));
    assert!(
        capacity.serves_in_order("profile-0"),
        "the profile the model composed as plain is still SDK-capable"
    );
    assert!(
        !capacity.serves_in_order("profile-1"),
        "the profile the model composed with both clients is still not"
    );
}
