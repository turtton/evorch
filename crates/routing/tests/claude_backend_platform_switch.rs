//! The platform switch of ADR 0053: macOS builds the Agent SDK backend's wiring, but until the
//! switch is turned on (step 6) a profile that chose the backend is refused there, as on any
//! platform that does not offer it, and nothing is started.
#![cfg(target_os = "macos")]

use routing::ProviderProfile;
use routing::factory::{FactoryOptions, build_subscription_clients};

// Given: on macOS, a subscription profile that explicitly chose the Agent SDK backend
// When: its clients are built
// Then: the build is refused because the backend is not offered on this platform yet
#[test]
fn an_explicit_sdk_backend_is_refused_while_the_platform_switch_is_off() {
    let config: config::ProviderProfileConfig = toml::from_str(
        r#"
type = "anthropic-subscription"
backend = { type = "agent-sdk", offline_mock = { bundle = "/nix/store/x-bridge", address = "127.0.0.1:9", ca_file = "/ca.pem" } }
"#,
    )
    .unwrap();
    let profile = ProviderProfile::try_from(("sdk", &config)).unwrap();
    const { assert!(!providers::provider::claude_agent_sdk::PLATFORM_ENABLED) };

    let Err(error) = build_subscription_clients(&profile, None, &FactoryOptions::default()) else {
        panic!("the backend was built while the platform switch is off");
    };

    assert!(error.to_string().contains("needs Linux"), "{error}");
}
